use std::collections::VecDeque;
use std::error::Error;
#[cfg(wdsp_has_rnnr_sbnr)]
use std::ffi::c_char;
use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;
#[cfg(wdsp_has_rnnr_sbnr)]
use std::sync::Once;
use std::time::{Duration, Instant};

use crate::radio_model::{
    AgcMode, DemodMode, NoiseBlankerMode, NoiseReductionMode, Nr2GainMethod, Nr2NpeMethod,
    PureSignalState, RadioModel, WbfmDeemphasis,
};
#[cfg(feature = "offline-puresignal-owner-adapters")]
mod native_owner;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod native_worker_scheduling;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_native;

const WDSP_RX_CHANNEL: i32 = 0;
const WDSP_TX_CHANNEL: i32 = 1;
const WDSP_DEXP_ID: i32 = 1;
pub const WDSP_AUDIO_RATE_HZ: u32 = 48_000;
pub const WDSP_RX_DSP_SIZE: usize = 256;
pub const TX_MIC_SAMPLES_PER_DSP_BLOCK: usize = 512;
const WDSP_TX_DSP_SIZE: usize = 2048;
const WDSP_TX_DSP_RATE_HZ: u32 = 96_000;
pub const WDSP_TX_IQ_RATE_HZ: u32 = 192_000;
const WDSP_TX_OUTPUT_SAMPLES: usize =
    TX_MIC_SAMPLES_PER_DSP_BLOCK * (WDSP_TX_IQ_RATE_HZ as usize / WDSP_AUDIO_RATE_HZ as usize);
const WDSP_PS_FEEDBACK_BLOCK_SAMPLES: usize = 1024;
const WDSP_PS_SATURN_HW_PEAK: f64 = 0.6121;

// Phase 0B B1 (docs/PHASE0B_B1_CHANNEL_STATE_LIVENESS.md §3.4): zero-input
// blocks fed through fexchange0 after SetChannelState(ch, 0, 0) so the WDSP
// down-slew can complete and its flushChannel thread can reset the ring
// buffers. Slew is tslewdown=0.010s: TX completes within ~1 call (2048 IQ out
// vs 1920-sample slew), while RX needs 2 calls (256 audio out vs 480-sample
// slew). Both retain a 2x DSP_MULT pipeline-depth margin.
const SLEW_FLUSH_BLOCKS_TX: usize = 8;
const SLEW_FLUSH_BLOCKS_RX: usize = 4;
const WDSP_AUDIO_FRAME_FLOATS: usize = 512;
const WDSP_ANR_TAPS: i32 = 64;
const WDSP_ANR_DELAY: i32 = 16;
const WDSP_ANR_GAIN: f64 = 0.0002;
const WDSP_ANR_LEAKAGE: f64 = 0.00005;
const WDSP_ANF_TAPS: i32 = 64;
const WDSP_ANF_DELAY: i32 = 16;
const WDSP_ANF_GAIN: f64 = 0.00012;
const WDSP_ANF_LEAKAGE: f64 = 0.00008;
const WDSP_NR_POSITION_POST_AGC: i32 = 1;
const WDSP_NR2_TRAIN_ZETA_THRESH: f64 = -0.5;
const WDSP_NR2_TRAIN_T2: f64 = 0.2;
#[allow(dead_code)]
const WDSP_NR4_WHITENING_FACTOR: f32 = 0.0;
#[allow(dead_code)]
const WDSP_NR4_NOISE_SCALING_TYPE: i32 = 0;

fn drain_front_into<T: Copy>(queue: &mut VecDeque<T>, destination: &mut [T]) {
    let (front, back) = queue.as_slices();
    let destination_len = destination.len();
    let front_len = front.len().min(destination_len);
    destination[..front_len].copy_from_slice(&front[..front_len]);
    destination[front_len..].copy_from_slice(&back[..destination_len - front_len]);
    drop(queue.drain(..destination_len));
}

// NoiseBlanker defaults (from pihpsdr receiver.c)
const NB_TAU: f64 = 0.00001;
const NB_HANGTIME: f64 = 0.00001;
const NB_ADVTIME: f64 = 0.00001;

// AGC modes (wdsp values)
const AGC_OFF: i32 = 0;
#[allow(dead_code)]
const AGC_MEDIUM: i32 = 3;
const AGC_FAST: i32 = 4;

// RXA meter type indices (from wdsp/RXA.h)
const RXA_S_AV: i32 = 1; // average S-meter value in dBm
const TXA_MIC_PK: i32 = 0;
const TXA_MIC_AV: i32 = 1;
const TXA_COMP_PK: i32 = 10;
const TXA_COMP_AV: i32 = 11;
const TXA_ALC_PK: i32 = 12;
const TXA_ALC_AV: i32 = 13;
const TXA_ALC_GAIN: i32 = 14;
const TXA_OUT_PK: i32 = 15;
const TXA_OUT_AV: i32 = 16;

#[cfg(wdsp_has_rnnr_sbnr)]
static LOAD_RNNR_MODEL: Once = Once::new();

unsafe extern "C" {
    fn OpenChannel(
        channel: i32,
        in_size: i32,
        dsp_size: i32,
        input_samplerate: i32,
        dsp_rate: i32,
        output_samplerate: i32,
        channel_type: i32,
        state: i32,
        tdelayup: f64,
        tslewup: f64,
        tdelaydown: f64,
        tslewdown: f64,
        bfo: i32,
    );
    fn CloseChannel(channel: i32);
    fn SetChannelState(channel: i32, state: i32, dmode: i32) -> i32;
    #[cfg(saturn_bridge_stub_native)]
    fn saturn_wdsp_stub_reset_channel_state_calls();
    #[cfg(saturn_bridge_stub_native)]
    fn saturn_wdsp_stub_dmode_one_call_count() -> u64;
    #[cfg(saturn_bridge_stub_native)]
    fn saturn_wdsp_stub_channel_state_call_count() -> u64;
    // State-preserving rate/size setters (pinned channel.c:168/197/211):
    // they rebuild only the pre/post-main I/O scaffolding and propagate the
    // new value into the existing RXA/TXA blocks — AGC/NR/notch adapted
    // state survives, unlike CloseChannel/OpenChannel.
    fn SetInputBuffsize(channel: i32, in_size: i32);
    fn SetInputSamplerate(channel: i32, samplerate: i32);
    fn SetDSPSamplerate(channel: i32, samplerate: i32);
    // Variable-ratio rate matcher (Guide §8.5, pinned rmatch.c/h) — Phase 0D
    // item 1. Signatures verified against rmatch.h:117-141.
    fn create_rmatchV(
        in_size: i32,
        out_size: i32,
        nom_inrate: i32,
        nom_outrate: i32,
        ringsize: i32,
        var: f64,
    ) -> *mut c_void;
    fn destroy_rmatchV(ptr: *mut c_void);
    fn xrmatchIN(ptr: *mut c_void, input: *const f64);
    fn xrmatchOUT(ptr: *mut c_void, output: *mut f64);
    fn getRMatchDiags(
        ptr: *mut c_void,
        underflows: *mut i32,
        overflows: *mut i32,
        var: *mut f64,
        ringsize: *mut i32,
        nring: *mut i32,
    );
    fn resetRMatchDiags(ptr: *mut c_void);
    fn setRMatchRingsize(ptr: *mut c_void, ringsize: i32);
    fn SetChannelTDelayUp(channel: i32, time: f64);
    fn SetChannelTSlewUp(channel: i32, time: f64);
    fn SetChannelTDelayDown(channel: i32, time: f64);
    fn SetChannelTSlewDown(channel: i32, time: f64);
    fn fexchange0(channel: i32, input: *const f64, output: *mut f64, error: *mut i32);

    // RX DSP
    fn SetRXAMode(channel: i32, mode: i32);
    fn RXASetPassband(channel: i32, low_hz: f64, high_hz: f64);
    fn RXASetNC(channel: i32, nc: i32);
    fn RXASetMP(channel: i32, mp: i32);
    fn SetRXABandpassWindow(channel: i32, wintype: i32);
    fn SetRXABandpassRun(channel: i32, run: i32);
    fn SetRXAAMDSBMode(channel: i32, sbmode: i32);
    fn SetRXAPanelRun(channel: i32, run: i32);
    fn SetRXAPanelSelect(channel: i32, select: i32);
    fn SetRXAPanelCopy(channel: i32, copy: i32);
    fn SetRXAPanelGain1(channel: i32, gain: f64);
    fn SetRXASSQLRun(channel: i32, run: i32);
    fn SetRXASSQLThreshold(channel: i32, threshold: f64);
    fn SetRXAAMSQRun(channel: i32, run: i32);
    fn SetRXAAMSQThreshold(channel: i32, threshold: f64);
    fn SetRXAAMSQMaxTail(channel: i32, tail: f64);
    fn SetRXAFMSQRun(channel: i32, run: i32);
    fn SetRXAFMSQThreshold(channel: i32, threshold: f64);
    #[cfg(wdsp_has_wbfm)]
    fn SetRXAWBFMdmph(channel: i32, dmph_run: i32, dmph_continent: i32);
    #[cfg(wdsp_has_wbfm)]
    fn GetRXAWBFMStereoIndicator(channel: i32) -> i32;

    // Noise Blanker 1 (preemptive) — must call create_anbEXT before Set* functions
    #[allow(improper_ctypes)]
    fn create_anbEXT(
        id: i32,
        run: i32,
        buffsize: i32,
        samplerate: f64,
        tau: f64,
        hangtime: f64,
        advtime: f64,
        backtau: f64,
        threshold: f64,
    );
    fn destroy_anbEXT(id: i32);
    fn xanbEXT(id: i32, input: *const f64, output: *mut f64);
    fn SetEXTANBRun(id: i32, run: i32);
    fn SetEXTANBTau(id: i32, tau: f64);
    fn SetEXTANBHangtime(id: i32, time: f64);
    fn SetEXTANBAdvtime(id: i32, time: f64);
    fn SetEXTANBThreshold(id: i32, thresh: f64);

    // Noise Blanker 2 (interpolating) — must call create_nobEXT before Set* functions
    #[allow(improper_ctypes)]
    fn create_nobEXT(
        id: i32,
        run: i32,
        mode: i32,
        buffsize: i32,
        samplerate: f64,
        slewtime: f64,
        hangtime: f64,
        advtime: f64,
        backtau: f64,
        threshold: f64,
    );
    fn destroy_nobEXT(id: i32);
    fn xnobEXT(id: i32, input: *const f64, output: *mut f64);
    fn SetEXTNOBRun(id: i32, run: i32);
    fn SetEXTNOBMode(id: i32, mode: i32);
    fn SetEXTNOBTau(id: i32, tau: f64);
    fn SetEXTNOBHangtime(id: i32, time: f64);
    fn SetEXTNOBAdvtime(id: i32, time: f64);
    fn SetEXTNOBThreshold(id: i32, thresh: f64);

    // Spectral Noise Blanker (LPC impulse detector/reconstructor)
    fn SetRXASNBARun(channel: i32, run: i32);
    fn SetRXASNBAOutputBandwidth(channel: i32, flow: f64, fhigh: f64);

    // Auto Notch Filter
    fn SetRXAANFRun(channel: i32, run: i32);
    fn SetRXAANFVals(channel: i32, taps: i32, delay: i32, gain: f64, leakage: f64);
    fn SetRXAANFPosition(channel: i32, position: i32);

    // Noise Reduction
    fn SetRXAANRRun(channel: i32, run: i32);
    fn SetRXAANRVals(channel: i32, taps: i32, delay: i32, gain: f64, leakage: f64);
    fn SetRXAANRPosition(channel: i32, position: i32);
    fn SetRXAEMNRRun(channel: i32, run: i32);
    fn SetRXAEMNRgainMethod(channel: i32, method: i32);
    fn SetRXAEMNRnpeMethod(channel: i32, method: i32);
    fn SetRXAEMNRaeRun(channel: i32, run: i32);
    fn SetRXAEMNRPosition(channel: i32, position: i32);
    fn SetRXAEMNRtrainZetaThresh(channel: i32, thresh: f64);
    fn SetRXAEMNRtrainT2(channel: i32, t2: f64);
    fn SetRXAEMNRpost2Run(channel: i32, run: i32);
    fn SetRXAEMNRpost2Nlevel(channel: i32, nlevel: f64);
    fn SetRXAEMNRpost2Factor(channel: i32, factor: f64);
    fn SetRXAEMNRpost2Rate(channel: i32, tc: f64);
    fn SetRXAEMNRpost2Taper(channel: i32, taper: i32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXARNNRRun(channel: i32, run: i32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn RNNRloadModel(file_path: *const c_char);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXARNNRPosition(channel: i32, position: i32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRRun(channel: i32, run: i32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRreductionAmount(channel: i32, amount: f32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRsmoothingFactor(channel: i32, factor: f32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRwhiteningFactor(channel: i32, factor: f32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRnoiseRescale(channel: i32, factor: f32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRpostFilterThreshold(channel: i32, threshold: f32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRnoiseScalingType(channel: i32, noise_scaling_type: i32);
    #[cfg(wdsp_has_rnnr_sbnr)]
    fn SetRXASBNRPosition(channel: i32, position: i32);

    #[cfg(wdsp_has_nnr)]
    fn SetRXANNRRun(channel: i32, run: i32);
    #[cfg(wdsp_has_nnr)]
    fn SetRXANNRModel(channel: i32, slot: i32) -> i32;
    #[cfg(wdsp_has_nnr)]
    fn GetRXANNRModel(channel: i32) -> i32;
    #[cfg(wdsp_has_nnr)]
    fn SetRXANNRMaskFloor(channel: i32, floor_db: f64);

    // AGC
    fn SetRXAAGCMode(channel: i32, mode: i32);
    fn SetRXAAGCSlope(channel: i32, slope: i32);
    fn SetRXAAGCTop(channel: i32, max_agc: f64);
    fn SetRXAAGCAttack(channel: i32, attack: i32);
    fn SetRXAAGCHang(channel: i32, hang: i32);
    fn SetRXAAGCDecay(channel: i32, decay: i32);
    fn SetRXAAGCHangThreshold(channel: i32, hangthreshold: i32);
    fn SetRXAAGCMaxInputLevel(channel: i32, level: f64);

    // Meter
    fn GetRXAMeter(channel: i32, mt: i32) -> f64;

    // TX DSP
    fn SetTXAMode(channel: i32, mode: i32);
    fn SetTXABandpassWindow(channel: i32, wintype: i32);
    fn SetTXABandpassRun(channel: i32, run: i32);
    fn SetTXABandpassFreqs(channel: i32, f_low: f64, f_high: f64);
    fn SetTXACFIRRun(channel: i32, run: i32);
    fn SetTXAAMSQRun(channel: i32, run: i32);
    fn SetTXAAMSQThreshold(channel: i32, threshold: f64);
    fn SetTXAAMSQMutedGain(channel: i32, db_level: f64);
    fn SetTXAALCSt(channel: i32, state: i32);
    fn SetTXAALCAttack(channel: i32, attack: i32);
    fn SetTXAALCDecay(channel: i32, decay: i32);
    fn SetTXAALCMaxGain(channel: i32, maxgain: f64);
    fn SetTXALevelerSt(channel: i32, state: i32);
    fn SetTXALevelerAttack(channel: i32, attack: i32);
    fn SetTXALevelerDecay(channel: i32, decay: i32);
    fn SetTXALevelerTop(channel: i32, maxgain: f64);
    fn SetTXAPreGenMode(channel: i32, mode: i32);
    fn SetTXAPreGenToneMag(channel: i32, mag: f64);
    fn SetTXAPreGenToneFreq(channel: i32, freq: f64);
    fn SetTXAPreGenRun(channel: i32, run: i32);
    fn SetTXAPanelRun(channel: i32, run: i32);
    fn SetTXAPanelSelect(channel: i32, select: i32);
    fn SetTXAPanelGain1(channel: i32, gain: f64);
    fn SetTXAPostGenRun(channel: i32, run: i32);
    fn SetTXAPHROTRun(channel: i32, run: i32);
    fn SetTXAPHROTCorner(channel: i32, corner_hz: f64);
    #[cfg(wdsp_has_phrot_auto)]
    fn SetTXAPHROTAutoMode(channel: i32, auto_mode: i32);

    // Graphic EQ (10-band) — RX and TX
    fn SetRXAEQRun(channel: i32, run: i32);
    fn SetRXAGrphEQ10(channel: i32, rxeq: *mut i32);
    fn SetTXAEQRun(channel: i32, run: i32);
    fn SetTXAGrphEQ10(channel: i32, txeq: *mut i32);

    // CFC (Continuous Frequency Compression)
    fn SetTXACFCOMPRun(channel: i32, run: i32);
    fn SetTXACFCOMPPosition(channel: i32, pos: i32);
    fn SetTXACFCOMPprofile(channel: i32, nfreqs: i32, f: *const f64, g: *const f64, e: *const f64);
    fn SetTXACFCOMPPrecomp(channel: i32, precomp: f64);
    fn SetTXACFCOMPPeqRun(channel: i32, run: i32);
    fn SetTXACFCOMPPrePeq(channel: i32, prepeq: f64);
    fn SetTXACompressorRun(channel: i32, run: i32);
    fn SetTXACompressorGain(channel: i32, gain: f64);
    fn SetTXAosctrlRun(channel: i32, run: i32);

    // PostGen — two-tone test signal generator (mode 2 = two-tone)
    fn SetTXAPostGenMode(channel: i32, mode: i32);
    fn SetTXAPostGenTTMag(channel: i32, mag1: f64, mag2: f64);
    fn SetTXAPostGenTTFreq(channel: i32, freq1: f64, freq2: f64);
    fn TXASetNC(channel: i32, nc: i32);
    fn TXASetMP(channel: i32, mp: i32);
    fn GetTXAMeter(channel: i32, mt: i32) -> f64;

    // PureSignal calibration and correction
    fn pscc(channel: i32, size: i32, tx: *mut f64, rx: *mut f64);
    fn SetPSMox(channel: i32, mox: i32);
    fn GetPSInfo(channel: i32, info: *mut i32);
    fn SetPSControl(channel: i32, reset: i32, mancal: i32, automode: i32, turnon: i32);
    fn SetPSLoopDelay(channel: i32, delay: f64);
    fn SetPSMoxDelay(channel: i32, delay: f64);
    fn SetPSTXDelay(channel: i32, delay: f64) -> f64;
    fn SetPSHWPeak(channel: i32, peak: f64);
    fn GetPSMaxTX(channel: i32, max_tx: *mut f64);
    fn SetPSFeedbackRate(channel: i32, rate: i32);

    // DEXP — external downward expander operating in-place on mic blocks.
    #[allow(improper_ctypes)]
    fn create_dexp(
        id: i32,
        run_dexp: i32,
        size: i32,
        input: *mut f64,
        output: *mut f64,
        rate: i32,
        detector_tau: f64,
        attack_time: f64,
        decay_time: f64,
        hold_time: f64,
        expansion_ratio: f64,
        hysteresis_ratio: f64,
        attack_threshold: f64,
        filter_taps: i32,
        window_type: i32,
        low_cut: f64,
        high_cut: f64,
        run_filter: i32,
        run_vox: i32,
        run_audio_delay: i32,
        audio_delay: f64,
        push_vox: Option<unsafe extern "C" fn(i32, i32)>,
        anti_vox_run: i32,
        anti_vox_size: i32,
        anti_vox_rate: i32,
        anti_vox_gain: f64,
        anti_vox_tau: f64,
    );
    fn destroy_dexp(id: i32);
    fn flush_dexp(id: i32);
    fn xdexp(id: i32);
    fn SetDEXPRun(id: i32, run: i32);
    fn SetDEXPExpansionRatio(id: i32, ratio: f64);
    fn SetDEXPAttackThreshold(id: i32, thresh: f64);
}

#[derive(Debug)]
pub enum WdspError {
    UnsupportedInputSampleRate(u32),
}

impl fmt::Display for WdspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedInputSampleRate(rate) => {
                write!(f, "unsupported WDSP input sample rate {rate} Hz")
            }
        }
    }
}

impl Error for WdspError {}

// ── RX Engine ────────────────────────────────────────────────────────────────

/// Clamp a requested audio frame size (in float32 samples) to the packetizer's
/// supported range, forced even for whole stereo sample pairs.
pub fn normalize_audio_frame_float_count(frame_float_count: usize) -> usize {
    frame_float_count.clamp(256, 8192) & !1usize
}

/// Feed zero-input blocks through `fexchange0` so a `SetChannelState(ch, 0, 0)`
/// down-slew can complete and WDSP's per-channel flushChannel thread can reset
/// the ring buffers (pinned WDSP 2.00 `iobuffs.c`). With `bfo = 1` each call
/// self-paces on `Sem_OutReady`, so this finishes in milliseconds without
/// artificial pacing. Returns true once the channel's exchange flag is observed
/// cleared — `fexchange0` then no-ops with `error == 0` and the sentinel output
/// untouched (`iobuffs.c:471`). `dmode = 1` must never be used instead: in a
/// single-threaded caller it always times out (~100 ms) and takes WDSP's
/// force-reset path, which skips `flush_iobuffs` and is the mechanical cause of
/// the zero-TX-IQ-after-first-MOX bug (see PHASE0B_B1 spec §3).
fn feed_slew_flush_blocks(
    channel_id: i32,
    input_len: usize,
    output_buffer: &mut [f64],
    max_blocks: usize,
) -> bool {
    let zeros = vec![0.0f64; input_len];
    for _ in 0..max_blocks {
        for sample in output_buffer.iter_mut() {
            *sample = f64::NAN;
        }
        let mut error = 0;
        unsafe {
            fexchange0(
                channel_id,
                zeros.as_ptr(),
                output_buffer.as_mut_ptr(),
                &mut error,
            );
        }
        if error == 0 && output_buffer.first().map(|s| s.is_nan()).unwrap_or(true) {
            // Exchange cleared only signals the flush. Observe its actual
            // completion in matched builds; older builds retain their delay
            // fallback before a subsequent state-1 transition.
            #[cfg(all(feature = "managed-puresignal", not(saturn_bridge_stub_native)))]
            {
                unsafe extern "C" {
                    fn saturn_channel_flush_complete(channel: i32) -> i32;
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
                loop {
                    if unsafe { saturn_channel_flush_complete(channel_id) } == 1 {
                        return true;
                    }
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            #[cfg(not(all(feature = "managed-puresignal", not(saturn_bridge_stub_native))))]
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
                return true;
            }
        }
    }
    false
}

/// The feeding owner must advance the OFF slew before asking WDSP to wait.
/// Otherwise dmode=1 waits for exchanges that this same thread cannot perform.
fn prepare_channel_close(channel: i32, input_len: usize, output: &mut [f64]) {
    unsafe {
        SetChannelState(channel, 0, 0);
    }
    if !feed_slew_flush_blocks(channel, input_len, output, 512) {
        eprintln!("saturn-bridge: channel {channel} close flush did not complete; retaining native bounded shutdown fallback");
    }
}

/// Complex samples per `xrmatchIN` call: browser frames of any length are
/// staged and fed in fixed chunks (adds at most 64/48000 ≈ 1.3 ms latency).
const MIC_RMATCH_IN_CHUNK: usize = 64;

/// Snapshot of the rate matcher's servo state (Phase 0D spec, §89.3 item 4).
#[derive(Clone, Copy, Debug, Default)]
pub struct MicRmatchDiags {
    pub underflows: i32,
    pub overflows: i32,
    pub var_ratio: f64,
    pub ringsize: i32,
    pub nring: i32,
}

/// Variable-ratio rate matcher between the browser-clocked mic stream and the
/// Pi-clocked WDSP TX block cadence (Phase 0D item 1,
/// docs/PHASE0D_CLOCK_DOMAIN.md). Mono samples are carried as complex `[s, 0]`;
/// the ring initializes and servos at half-full, so added latency is
/// ringsize/2 complex samples. `xrmatchOUT` always yields a full block —
/// underflow slews to silence and recovery up-slews, replacing the legacy
/// hold-last/zero fill. Owned by the TX thread; not Send.
pub struct MicRateMatcher {
    ptr: NonNull<c_void>,
    ringsize: i32,
    stage: Vec<f64>,
    out_buf: Vec<f64>,
    last_underflows: i32,
}

impl MicRateMatcher {
    /// `latency_samples` (the operator's mic-prefill setting) becomes the
    /// servo setpoint: ringsize = 2 × latency.
    pub fn new(latency_samples: usize) -> Self {
        let ringsize = mic_rmatch_ring_size(latency_samples);
        let ptr = NonNull::new(unsafe {
            create_rmatchV(
                MIC_RMATCH_IN_CHUNK as i32,
                TX_MIC_SAMPLES_PER_DSP_BLOCK as i32,
                WDSP_AUDIO_RATE_HZ as i32,
                WDSP_AUDIO_RATE_HZ as i32,
                ringsize,
                1.0,
            )
        })
        .expect("WDSP create_rmatchV returned null");
        Self {
            ptr,
            ringsize,
            stage: Vec::with_capacity(MIC_RMATCH_IN_CHUNK * 4),
            out_buf: vec![0.0; TX_MIC_SAMPLES_PER_DSP_BLOCK * 2],
            last_underflows: 0,
        }
    }

    /// Feed arriving mono mic samples (browser clock domain).
    pub fn feed(&mut self, mono: &[f32]) {
        self.stage
            .extend(mono.iter().flat_map(|&sample| [f64::from(sample), 0.0]));
        let chunk_floats = MIC_RMATCH_IN_CHUNK * 2;
        let mut offset = 0;
        while self.stage.len() - offset >= chunk_floats {
            unsafe {
                xrmatchIN(self.ptr.as_ptr(), self.stage[offset..].as_ptr());
            }
            offset += chunk_floats;
        }
        self.stage.drain(..offset);
    }

    /// Pull one 512-sample mono block (Pi clock domain). Returns true when the
    /// servo ring underflowed while producing it (output is slewed silence).
    pub fn take_block(&mut self, block: &mut Vec<f32>) -> bool {
        unsafe {
            xrmatchOUT(self.ptr.as_ptr(), self.out_buf.as_mut_ptr());
        }
        block.clear();
        block.extend(
            self.out_buf
                .chunks_exact(2)
                .map(|complex| complex[0] as f32),
        );
        let diags = self.diags();
        let underflowed = diags.underflows != self.last_underflows;
        self.last_underflows = diags.underflows;
        underflowed
    }

    /// Full reset for a new transmission: setRMatchRingsize with the same size
    /// stops the matcher, rebuilds all internal state (ring re-primed
    /// half-full with silence), and restarts (~10 ms) — there is no separate
    /// flush API in WDSP 2.00.
    pub fn reset(&mut self) {
        unsafe {
            setRMatchRingsize(self.ptr.as_ptr(), self.ringsize);
            resetRMatchDiags(self.ptr.as_ptr());
        }
        self.stage.clear();
        self.last_underflows = 0;
    }

    pub fn diags(&self) -> MicRmatchDiags {
        let mut diags = MicRmatchDiags::default();
        unsafe {
            getRMatchDiags(
                self.ptr.as_ptr(),
                &mut diags.underflows,
                &mut diags.overflows,
                &mut diags.var_ratio,
                &mut diags.ringsize,
                &mut diags.nring,
            );
        }
        diags
    }
}

impl Drop for MicRateMatcher {
    fn drop(&mut self) {
        unsafe {
            destroy_rmatchV(self.ptr.as_ptr());
        }
    }
}

fn mic_rmatch_ring_size(latency_samples: usize) -> i32 {
    latency_samples
        .max(TX_MIC_SAMPLES_PER_DSP_BLOCK)
        .saturating_mul(2)
        .min(i32::MAX as usize) as i32
}

pub struct WdspRxEngine {
    channel_id: i32,
    input_sample_rate_hz: u32,
    dsp_sample_rate_hz: u32,
    mode: DemodMode,
    volume_db: f64,
    noise_reduction_mode: NoiseReductionMode,
    nnr_model_slot: Option<i32>,
    noise_reduction_level: f64,
    nr2_gain_method: Nr2GainMethod,
    nr2_npe_method: Nr2NpeMethod,
    nr2_post_filter_enabled: bool,
    wbfm_deemphasis: WbfmDeemphasis,
    wbfm_stereo_detected: bool,
    nb_mode: NoiseBlankerMode,
    nb_threshold: f64,
    anf_enabled: bool,
    anf_taps: i32,
    anf_delay: i32,
    anf_gain: f64,
    anf_leakage: f64,
    agc_mode: AgcMode,
    agc_gain: f64,
    anr_taps: i32,
    anr_delay: i32,
    anr_gain: f64,
    anr_leakage: f64,
    filter_low_hz: i32,
    filter_high_hz: i32,
    input_complex_samples: usize,
    output_audio_frames: usize,
    input_buffer: Vec<f64>,
    input_buffer_fill: usize,
    output_buffer: Vec<f64>,
    audio_frame_buffer: Vec<f32>,
    audio_frame_fill: usize,
    frame_float_count: usize,
    last_meter_dbm: Option<f32>,
    nb_initialized: bool,
    rx_suspended: bool,
    audio_output_enabled: bool,
    performance: crate::xdma_telemetry::SharedRxPerformance,
    rx_fft_size: u32,
    rx_low_latency: bool,
    rx_eq_enabled: bool,
    rx_eq_bands: [i32; 11],
    ssql_enabled: bool,
    ssql_threshold: f64,
}

impl WdspRxEngine {
    pub fn new(model: &RadioModel) -> Result<Self, WdspError> {
        let mut engine = Self {
            channel_id: WDSP_RX_CHANNEL,
            input_sample_rate_hz: 0,
            dsp_sample_rate_hz: 0,
            mode: DemodMode::Unknown,
            volume_db: -10.0,
            noise_reduction_mode: NoiseReductionMode::Off,
            nnr_model_slot: None,
            noise_reduction_level: 100.0,
            nr2_gain_method: Nr2GainMethod::Gamma,
            nr2_npe_method: Nr2NpeMethod::Osms,
            nr2_post_filter_enabled: true,
            wbfm_deemphasis: WbfmDeemphasis::NorthAmerica,
            wbfm_stereo_detected: false,
            nb_mode: NoiseBlankerMode::Off,
            nb_threshold: 4.95,
            anf_enabled: false,
            anf_taps: WDSP_ANF_TAPS,
            anf_delay: WDSP_ANF_DELAY,
            anf_gain: WDSP_ANF_GAIN,
            anf_leakage: WDSP_ANF_LEAKAGE,
            agc_mode: AgcMode::Medium,
            agc_gain: 80.0,
            anr_taps: WDSP_ANR_TAPS,
            anr_delay: WDSP_ANR_DELAY,
            anr_gain: WDSP_ANR_GAIN,
            anr_leakage: WDSP_ANR_LEAKAGE,
            filter_low_hz: 0,
            filter_high_hz: 0,
            input_complex_samples: 0,
            output_audio_frames: 0,
            input_buffer: Vec::new(),
            input_buffer_fill: 0,
            output_buffer: Vec::new(),
            audio_frame_buffer: vec![0.0; WDSP_AUDIO_FRAME_FLOATS],
            audio_frame_fill: 0,
            frame_float_count: WDSP_AUDIO_FRAME_FLOATS,
            last_meter_dbm: None,
            nb_initialized: false,
            rx_suspended: false,
            audio_output_enabled: true,
            performance: Default::default(),
            rx_fft_size: model.desired.rx_fft_size,
            rx_low_latency: model.desired.rx_low_latency,
            rx_eq_enabled: false,
            rx_eq_bands: [0i32; 11],
            ssql_enabled: false,
            ssql_threshold: 16.0,
        };
        engine.reconfigure(model)?;
        Ok(engine)
    }

    pub(crate) fn nnr_model_slot(&self) -> Option<i32> {
        self.nnr_model_slot
    }

    pub(crate) fn performance(&self) -> &crate::xdma_telemetry::SharedRxPerformance {
        &self.performance
    }

    pub fn smeter_dbm(&self) -> Option<f32> {
        // Raw WDSP DDC-output domain. Antenna attenuation and radio
        // calibration are added only when the value is published.
        self.last_meter_dbm
    }

    pub fn wbfm_stereo_detected(&self) -> bool {
        self.wbfm_stereo_detected
    }

    pub fn sync_model(&mut self, model: &RadioModel) -> Result<(), WdspError> {
        if model.desired.ddc0_sample_rate_khz as u32 * 1000 != self.input_sample_rate_hz
            || rx_dsp_rate_for_mode(model.desired.mode) != self.dsp_sample_rate_hz
        {
            self.reconfigure(model)?;
            return Ok(());
        }

        if model.desired.mode != self.mode {
            self.mode = model.desired.mode;
            self.wbfm_stereo_detected = false;
            unsafe {
                SetRXAMode(self.channel_id, wdsp_mode(self.mode));
            }
            apply_channel_slew_timing(self.channel_id, self.mode);
            self.apply_squelch();
            self.apply_noise_blanker();
            self.apply_agc();
            self.apply_noise_reduction();
        }

        if model.desired.rx_wbfm_deemphasis != self.wbfm_deemphasis {
            self.wbfm_deemphasis = model.desired.rx_wbfm_deemphasis;
            self.apply_wbfm_deemphasis();
        }

        if (model.desired.rx_volume_db - self.volume_db).abs() > f64::EPSILON {
            self.volume_db = model.desired.rx_volume_db;
            unsafe {
                SetRXAPanelGain1(self.channel_id, 1.0);
            }
        }

        if model.desired.rx_ssql_enabled != self.ssql_enabled
            || (model.desired.rx_ssql_threshold - self.ssql_threshold).abs() > f64::EPSILON
        {
            self.ssql_enabled = model.desired.rx_ssql_enabled;
            self.ssql_threshold = model.desired.rx_ssql_threshold;
            self.apply_squelch();
        }

        if model.desired.rx_noise_reduction_mode != self.noise_reduction_mode
            || (model.desired.rx_noise_reduction_level - self.noise_reduction_level).abs()
                > f64::EPSILON
            || model.desired.rx_nr2_gain_method != self.nr2_gain_method
            || model.desired.rx_nr2_npe_method != self.nr2_npe_method
            || model.desired.rx_nr2_post_filter_enabled != self.nr2_post_filter_enabled
            || model.desired.rx_anr_taps != self.anr_taps
            || model.desired.rx_anr_delay != self.anr_delay
            || (model.desired.rx_anr_gain - self.anr_gain).abs() > f64::EPSILON
            || (model.desired.rx_anr_leakage - self.anr_leakage).abs() > f64::EPSILON
        {
            self.noise_reduction_mode = model.desired.rx_noise_reduction_mode;
            self.noise_reduction_level = model.desired.rx_noise_reduction_level;
            self.nr2_gain_method = model.desired.rx_nr2_gain_method;
            self.nr2_npe_method = model.desired.rx_nr2_npe_method;
            self.nr2_post_filter_enabled = model.desired.rx_nr2_post_filter_enabled;
            self.anr_taps = model.desired.rx_anr_taps;
            self.anr_delay = model.desired.rx_anr_delay;
            self.anr_gain = model.desired.rx_anr_gain;
            self.anr_leakage = model.desired.rx_anr_leakage;
            self.apply_noise_reduction();
        }

        if model.desired.nb_mode != self.nb_mode
            || (model.desired.nb_threshold - self.nb_threshold).abs() > f64::EPSILON
        {
            self.nb_mode = model.desired.nb_mode;
            self.nb_threshold = model.desired.nb_threshold;
            self.apply_noise_blanker();
        }

        if model.desired.anf_enabled != self.anf_enabled
            || model.desired.rx_anf_taps != self.anf_taps
            || model.desired.rx_anf_delay != self.anf_delay
            || (model.desired.rx_anf_gain - self.anf_gain).abs() > f64::EPSILON
            || (model.desired.rx_anf_leakage - self.anf_leakage).abs() > f64::EPSILON
        {
            self.anf_enabled = model.desired.anf_enabled;
            self.anf_taps = model.desired.rx_anf_taps;
            self.anf_delay = model.desired.rx_anf_delay;
            self.anf_gain = model.desired.rx_anf_gain;
            self.anf_leakage = model.desired.rx_anf_leakage;
            self.apply_anf();
        }

        if model.desired.agc_mode != self.agc_mode {
            self.agc_mode = model.desired.agc_mode;
            self.apply_agc();
        }

        if (model.desired.agc_gain - self.agc_gain).abs() > f64::EPSILON {
            self.agc_gain = model.desired.agc_gain;
            self.apply_agc();
        }

        if model.desired.filter_low_hz != self.filter_low_hz
            || model.desired.filter_high_hz != self.filter_high_hz
        {
            self.filter_low_hz = model.desired.filter_low_hz;
            self.filter_high_hz = model.desired.filter_high_hz;
            unsafe {
                RXASetPassband(
                    self.channel_id,
                    self.filter_low_hz as f64,
                    self.filter_high_hz as f64,
                );
            }
            self.apply_noise_blanker();
        }

        if model.desired.rx_fft_size != self.rx_fft_size
            || model.desired.rx_low_latency != self.rx_low_latency
        {
            self.rx_fft_size = model.desired.rx_fft_size;
            self.rx_low_latency = model.desired.rx_low_latency;
            unsafe {
                RXASetNC(self.channel_id, self.rx_fft_size as i32);
                RXASetMP(self.channel_id, self.rx_low_latency as i32);
            }
        }

        if model.desired.rx_eq_enabled != self.rx_eq_enabled
            || model.desired.rx_eq_bands != self.rx_eq_bands
        {
            self.rx_eq_enabled = model.desired.rx_eq_enabled;
            self.rx_eq_bands = model.desired.rx_eq_bands;
            unsafe {
                SetRXAGrphEQ10(self.channel_id, self.rx_eq_bands.as_mut_ptr());
                SetRXAEQRun(
                    self.channel_id,
                    (self.rx_eq_enabled && self.audio_output_enabled) as i32,
                );
            }
        }

        Ok(())
    }

    /// Stop the RX channel for the duration of MOX (Phase 0B B1 §2.2). The
    /// channel is stopped — not fed TX energy and not starved mid-slew — so
    /// AGC/NR state neither pumps on local TX energy nor slews to maximum on
    /// zero input, and unkey recovery is a clean up-slew. Idempotent.
    pub fn suspend_for_tx(&mut self) {
        if self.rx_suspended {
            return;
        }
        self.rx_suspended = true;
        unsafe {
            SetChannelState(self.channel_id, 0, 0);
        }
        let flushed = feed_slew_flush_blocks(
            self.channel_id,
            self.input_buffer.len(),
            &mut self.output_buffer,
            SLEW_FLUSH_BLOCKS_RX,
        );
        if !flushed {
            // RX is an audio-quality path, not an RF-safety path: log and
            // continue; resume still issues a clean state-1 up-slew.
            eprintln!(
                "saturn-bridge: RX channel down-slew flush did not complete within {SLEW_FLUSH_BLOCKS_RX} blocks"
            );
        }
        self.input_buffer_fill = 0;
        self.audio_frame_fill = 0;
    }

    /// Restart the RX channel after MOX (Phase 0B B1 §2.2). Idempotent.
    pub fn resume_from_tx(&mut self) {
        if !self.rx_suspended {
            return;
        }
        self.rx_suspended = false;
        self.input_buffer_fill = 0;
        self.audio_frame_fill = 0;
        unsafe {
            SetChannelState(self.channel_id, 1, 0);
        }
    }

    /// Meter-only consumers retain the normal passband and S-meter path.
    /// Audio processing and packet assembly resume from the saved profile.
    pub(crate) fn set_audio_output_enabled(&mut self, enabled: bool) {
        if self.audio_output_enabled == enabled {
            return;
        }
        self.audio_output_enabled = enabled;
        self.audio_frame_fill = 0;
        self.apply_noise_reduction();
        self.apply_anf();
        unsafe {
            SetRXAEQRun(self.channel_id, (enabled && self.rx_eq_enabled) as i32);
        }
    }

    pub fn rx_volume_db(&self) -> f64 {
        self.volume_db
    }

    /// Process interleaved IQ and deliver each complete stereo audio frame.
    ///
    /// The staging buffers are fixed and reused. This keeps the RX hot path
    /// allocation-free after configuration while preserving the exact WDSP
    /// block size and audio packet boundaries used before this optimization.
    pub fn process_iq<F>(&mut self, iq_samples: &[f32], on_audio_frame: F)
    where
        F: FnMut(&[f32]),
    {
        self.process_iq_observed(iq_samples, on_audio_frame, |_| {});
    }

    pub(crate) fn process_iq_observed(
        &mut self,
        iq_samples: &[f32],
        mut on_audio_frame: impl FnMut(&[f32]),
        mut on_exchange: impl FnMut(Duration),
    ) {
        // Defensive: a suspended channel's fexchange0 is a no-op that leaves
        // the output buffer stale with error == 0 (iobuffs.c:471); never
        // consume it (B1 INV-2 analogue for RX).
        if self.rx_suspended {
            return;
        }

        let mut source_offset = 0;
        while source_offset < iq_samples.len() {
            let copy_count = (self.input_buffer.len() - self.input_buffer_fill)
                .min(iq_samples.len() - source_offset);
            let source = &iq_samples[source_offset..source_offset + copy_count];
            let destination =
                &mut self.input_buffer[self.input_buffer_fill..self.input_buffer_fill + copy_count];
            for (output, &input) in destination.iter_mut().zip(source) {
                *output = input as f64;
            }
            source_offset += copy_count;
            self.input_buffer_fill += copy_count;

            if self.input_buffer_fill != self.input_buffer.len() {
                continue;
            }
            self.input_buffer_fill = 0;

            let mut error = 0;
            unsafe {
                if self.nb_initialized {
                    xanbEXT(
                        self.channel_id,
                        self.input_buffer.as_ptr(),
                        self.input_buffer.as_mut_ptr(),
                    );
                    xnobEXT(
                        self.channel_id,
                        self.input_buffer.as_ptr(),
                        self.input_buffer.as_mut_ptr(),
                    );
                }
                let started = Instant::now();
                fexchange0(
                    self.channel_id,
                    self.input_buffer.as_ptr(),
                    self.output_buffer.as_mut_ptr(),
                    &mut error,
                );
                let elapsed = started.elapsed();
                self.performance.exchange.record(elapsed);
                on_exchange(elapsed);
                self.performance.input_pairs = self
                    .performance
                    .input_pairs
                    .saturating_add(self.input_complex_samples as u64);
            }

            if error != 0 {
                eprintln!("saturn-bridge: wdsp fexchange0 error {error}");
                continue;
            }

            self.last_meter_dbm = Some(unsafe { GetRXAMeter(self.channel_id, RXA_S_AV) } as f32);

            #[cfg(wdsp_has_wbfm)]
            {
                self.wbfm_stereo_detected = self.mode == DemodMode::Wfm
                    && unsafe { GetRXAWBFMStereoIndicator(self.channel_id) != 0 };
            }
            #[cfg(not(wdsp_has_wbfm))]
            {
                self.wbfm_stereo_detected = false;
            }

            if !self.audio_output_enabled {
                continue;
            }
            if self.mode == DemodMode::Wfm && wbfm_supported() {
                // RXA WBFM outputs true L/R audio and bypasses the panel gain block.
                for index in (0..self.output_buffer.len()).step_by(2) {
                    let left = (self.output_buffer[index] as f32).clamp(-1.0, 1.0);
                    let right = (self.output_buffer[index + 1] as f32).clamp(-1.0, 1.0);
                    self.push_audio_pair(left, right, &mut on_audio_frame);
                }
            } else {
                // Voice modes are mono; duplicate the left channel for browser stereo audio.
                for index in (0..self.output_buffer.len()).step_by(2) {
                    let mono = (self.output_buffer[index] as f32).clamp(-1.0, 1.0);
                    self.push_audio_pair(mono, mono, &mut on_audio_frame);
                }
            }
        }
    }

    #[inline]
    fn push_audio_pair<F>(&mut self, left: f32, right: f32, on_audio_frame: &mut F)
    where
        F: FnMut(&[f32]),
    {
        self.audio_frame_buffer[self.audio_frame_fill] = left;
        self.audio_frame_buffer[self.audio_frame_fill + 1] = right;
        self.audio_frame_fill += 2;
        if self.audio_frame_fill == self.frame_float_count {
            self.performance.audio_frames = self.performance.audio_frames.saturating_add(1);
            on_audio_frame(&self.audio_frame_buffer);
            self.audio_frame_fill = 0;
        }
    }

    pub fn audio_sample_rate_hz(&self) -> u32 {
        WDSP_AUDIO_RATE_HZ
    }

    pub fn set_audio_frame_float_count(&mut self, frame_float_count: usize) -> usize {
        let normalized = normalize_audio_frame_float_count(frame_float_count);
        if normalized != self.frame_float_count {
            self.frame_float_count = normalized;
            self.audio_frame_buffer.resize(normalized, 0.0);
            self.audio_frame_fill = 0;
        }
        normalized
    }

    pub fn reset_stream_buffers(&mut self) {
        self.input_buffer_fill = 0;
        self.audio_frame_fill = 0;
        self.input_buffer.fill(0.0);
        self.output_buffer.fill(0.0);
    }

    /// Resume after an idle media subscription gap. WDSP has no wall-clock
    /// input requirement: its worker waits for the next input block. Keep that
    /// channel running and discard only our partial input/audio packets.
    ///
    /// Do NOT down-slew/flush/restart here. Native flushChannel runs
    /// asynchronously and can set exec_bypass after SetChannelState(1), leaving
    /// fexchange0 waiting forever for output from a bypassed DSP worker. An
    /// arbitrary sleep is not a flush-completion barrier. Subscription changes
    /// do not require that channel lifecycle transition (unlike MOX/retuning).
    pub fn restart_after_input_gap(&mut self) -> bool {
        self.reset_stream_buffers();
        self.last_meter_dbm = None;
        self.wbfm_stereo_detected = false;
        true
    }

    pub fn reset_audio_packetizer(&mut self) {
        self.audio_frame_fill = 0;
    }

    fn reconfigure(&mut self, model: &RadioModel) -> Result<(), WdspError> {
        let input_sample_rate_hz = model.desired.ddc0_sample_rate_khz as u32 * 1000;
        let dsp_sample_rate_hz = rx_dsp_rate_for_mode(model.desired.mode);
        let input_ratio = input_sample_rate_hz / dsp_sample_rate_hz;
        let output_ratio = dsp_sample_rate_hz / WDSP_AUDIO_RATE_HZ;
        if input_ratio == 0
            || input_sample_rate_hz % dsp_sample_rate_hz != 0
            || !input_ratio.is_power_of_two()
            || output_ratio == 0
            || dsp_sample_rate_hz % WDSP_AUDIO_RATE_HZ != 0
            || !output_ratio.is_power_of_two()
        {
            return Err(WdspError::UnsupportedInputSampleRate(input_sample_rate_hz));
        }

        let first_open = self.input_sample_rate_hz == 0;

        if !first_open && !self.rx_suspended {
            // Phase 0B B6: state-preserving retune (WDSP Guide §3.3). Stop to
            // state 0 with a fed flush FIRST, using the old buffer sizes:
            // (a) the graceful down-slew avoids WDSP's dmode=1 force-reset;
            // (b) the rate setters' internal SetChannelState(0, 1) no-ops on
            // an already-stopped channel, so their ~100 ms timeout path is
            // never taken; (c) SetInputSamplerate clears the exchange flag
            // without touching the state field, so resuming from a state-1
            // field would hit SetChannelState's no-change guard and never
            // restart the channel — stopping first makes the resume a real
            // 0 -> 1 transition. When rx_suspended, suspend_for_tx() already
            // stopped and flushed the channel.
            unsafe {
                SetChannelState(self.channel_id, 0, 0);
            }
            let input_len = self.input_buffer.len();
            let flushed = feed_slew_flush_blocks(
                self.channel_id,
                input_len,
                &mut self.output_buffer,
                SLEW_FLUSH_BLOCKS_RX,
            );
            if !flushed {
                // Not fatal here: the rate setters rebuild the I/O buffers
                // wholesale (pre/post_main destroy + build).
                eprintln!(
                    "saturn-bridge: RX down-slew flush incomplete before retune; rate setters rebuild the I/O buffers"
                );
            }
        }

        #[cfg(wdsp_has_rnnr_sbnr)]
        LOAD_RNNR_MODEL.call_once(|| unsafe {
            RNNRloadModel(std::ptr::null());
        });

        self.input_sample_rate_hz = input_sample_rate_hz;
        self.dsp_sample_rate_hz = dsp_sample_rate_hz;
        self.rx_fft_size = model.desired.rx_fft_size;
        self.rx_low_latency = model.desired.rx_low_latency;
        self.mode = model.desired.mode;
        self.volume_db = model.desired.rx_volume_db;
        self.noise_reduction_mode = model.desired.rx_noise_reduction_mode;
        self.noise_reduction_level = model.desired.rx_noise_reduction_level;
        self.nr2_gain_method = model.desired.rx_nr2_gain_method;
        self.nr2_npe_method = model.desired.rx_nr2_npe_method;
        self.nr2_post_filter_enabled = model.desired.rx_nr2_post_filter_enabled;
        self.wbfm_deemphasis = model.desired.rx_wbfm_deemphasis;
        self.wbfm_stereo_detected = false;
        self.nb_mode = model.desired.nb_mode;
        self.nb_threshold = model.desired.nb_threshold;
        self.anf_enabled = model.desired.anf_enabled;
        self.anf_taps = model.desired.rx_anf_taps;
        self.anf_delay = model.desired.rx_anf_delay;
        self.anf_gain = model.desired.rx_anf_gain;
        self.anf_leakage = model.desired.rx_anf_leakage;
        self.agc_mode = model.desired.agc_mode;
        self.agc_gain = model.desired.agc_gain;
        self.anr_taps = model.desired.rx_anr_taps;
        self.anr_delay = model.desired.rx_anr_delay;
        self.anr_gain = model.desired.rx_anr_gain;
        self.anr_leakage = model.desired.rx_anr_leakage;
        self.filter_low_hz = model.desired.filter_low_hz;
        self.filter_high_hz = model.desired.filter_high_hz;
        self.ssql_enabled = model.desired.rx_ssql_enabled;
        self.ssql_threshold = model.desired.rx_ssql_threshold;
        self.input_complex_samples = (input_ratio as usize) * WDSP_RX_DSP_SIZE;
        self.output_audio_frames = WDSP_RX_DSP_SIZE / output_ratio as usize;
        self.input_buffer = vec![0.0; self.input_complex_samples * 2];
        self.input_buffer_fill = 0;
        self.output_buffer = vec![0.0; self.output_audio_frames * 2];
        self.audio_frame_buffer.resize(self.frame_float_count, 0.0);
        self.audio_frame_fill = 0;

        unsafe {
            if first_open {
                OpenChannel(
                    self.channel_id,
                    self.input_complex_samples as i32,
                    WDSP_RX_DSP_SIZE as i32,
                    self.input_sample_rate_hz as i32,
                    self.dsp_sample_rate_hz as i32,
                    WDSP_AUDIO_RATE_HZ as i32,
                    0,
                    1,
                    0.010,
                    0.025,
                    0.0,
                    0.010,
                    1,
                );
            } else {
                // B6 retune: each setter self-guards on no-change, so only
                // values that actually changed trigger a scaffolding rebuild.
                // RXA DSP state (AGC hang, NR adaptation, notch db) survives.
                SetInputBuffsize(self.channel_id, self.input_complex_samples as i32);
                SetInputSamplerate(self.channel_id, self.input_sample_rate_hz as i32);
                SetDSPSamplerate(self.channel_id, self.dsp_sample_rate_hz as i32);
            }
            apply_channel_slew_timing(self.channel_id, self.mode);
            SetRXABandpassWindow(self.channel_id, 1);
            SetRXABandpassRun(self.channel_id, 1);
            SetRXAAMDSBMode(self.channel_id, 0);
            SetRXAPanelRun(self.channel_id, 1);
            SetRXAPanelSelect(self.channel_id, 3); // use both I and Q input
            SetRXAPanelCopy(self.channel_id, 1); // copy I→Q so both speakers get audio
            SetRXAPanelGain1(self.channel_id, 1.0);
            RXASetNC(self.channel_id, model.desired.rx_fft_size as i32);
            // Thetis defaults to Low_Latency (MP=1) for both RX and TX.
            // Linear phase (MP=0) adds NC/2 samples of group delay;
            // minimum phase (MP=1) cuts that drastically.
            RXASetMP(self.channel_id, self.rx_low_latency as i32);
            SetRXAMode(self.channel_id, wdsp_mode(self.mode));
            RXASetPassband(
                self.channel_id,
                self.filter_low_hz as f64,
                self.filter_high_hz as f64,
            );

            // Create (or re-create) the EXT NB objects for this channel
            if self.nb_initialized {
                destroy_anbEXT(self.channel_id);
                destroy_nobEXT(self.channel_id);
            }
            let sr = self.input_sample_rate_hz as f64;
            create_anbEXT(
                self.channel_id,
                1,
                self.input_complex_samples as i32,
                sr,
                0.0001,
                0.0001,
                0.0001,
                0.05,
                20.0,
            );
            create_nobEXT(
                self.channel_id,
                1,
                0,
                self.input_complex_samples as i32,
                sr,
                0.0001,
                0.0001,
                0.0001,
                0.05,
                20.0,
            );
        }
        self.nb_initialized = true;
        unsafe {
            SetRXAEQRun(self.channel_id, 0);
        }
        self.apply_agc();
        self.apply_squelch();
        self.apply_wbfm_deemphasis();
        self.apply_noise_blanker();
        self.apply_anf();
        self.apply_noise_reduction();
        // Resume only when not suspended for TX: during MOX the channel stays
        // stopped and resume_from_tx() owns the state-1 transition on unkey
        // (this also removes the pre-B6 edge where a mid-MOX reconfigure
        // restarted the channel). First open starts running via OpenChannel.
        if !first_open && !self.rx_suspended {
            unsafe {
                SetChannelState(self.channel_id, 1, 0);
            }
        }
        Ok(())
    }

    fn apply_wbfm_deemphasis(&self) {
        #[cfg(wdsp_has_wbfm)]
        if self.mode == DemodMode::Wfm {
            let (run, continent) = self.wbfm_deemphasis.wdsp_values();
            unsafe {
                SetRXAWBFMdmph(self.channel_id, run, continent);
            }
        }
    }

    fn apply_agc(&self) {
        let agc_mode = if self.agc_mode == AgcMode::Off {
            AGC_OFF
        } else {
            match self.mode {
                DemodMode::DigU | DemodMode::DigL | DemodMode::Cwl | DemodMode::Cwu => AGC_FAST,
                _ => self.agc_mode.wdsp_value(),
            }
        };
        unsafe {
            SetRXAAGCMode(self.channel_id, agc_mode);
            SetRXAAGCSlope(self.channel_id, 35);
            SetRXAAGCTop(self.channel_id, self.agc_gain.clamp(0.0, 100.0));
            SetRXAAGCMaxInputLevel(self.channel_id, 1.0);
            match agc_mode {
                AGC_OFF => {}
                AGC_FAST => {
                    SetRXAAGCAttack(self.channel_id, 2);
                    SetRXAAGCHang(self.channel_id, 0);
                    SetRXAAGCDecay(self.channel_id, 50);
                    SetRXAAGCHangThreshold(self.channel_id, 100);
                }
                1 => {
                    // LONG
                    SetRXAAGCAttack(self.channel_id, 2);
                    SetRXAAGCHang(self.channel_id, 2000);
                    SetRXAAGCDecay(self.channel_id, 2000);
                    SetRXAAGCHangThreshold(self.channel_id, 100);
                }
                2 => {
                    // SLOW
                    SetRXAAGCAttack(self.channel_id, 2);
                    SetRXAAGCHang(self.channel_id, 1000);
                    SetRXAAGCDecay(self.channel_id, 500);
                    SetRXAAGCHangThreshold(self.channel_id, 100);
                }
                _ => {
                    // MEDIUM
                    SetRXAAGCAttack(self.channel_id, 2);
                    SetRXAAGCHang(self.channel_id, 0);
                    SetRXAAGCDecay(self.channel_id, 250);
                    SetRXAAGCHangThreshold(self.channel_id, 100);
                }
            }
        }
    }

    fn apply_squelch(&self) {
        let slider = self.ssql_threshold.clamp(0.0, 100.0);
        let enabled = self.ssql_enabled;
        let voice = enabled && speech_squelch_supported_for_mode(self.mode);
        let am = enabled && am_squelch_supported_for_mode(self.mode);
        let fm = enabled && matches!(self.mode, DemodMode::Fm | DemodMode::Wfm);
        unsafe {
            // Voice SQL uses a normalized voice/noise classifier threshold.
            SetRXASSQLThreshold(self.channel_id, slider / 100.0);
            SetRXASSQLRun(self.channel_id, voice as i32);

            // AM SQL accepts a signal threshold in dBm. Preserve the familiar
            // 0..100 operator scale while mapping it across -160..-60 dBm.
            SetRXAAMSQThreshold(self.channel_id, -160.0 + slider);
            SetRXAAMSQMaxTail(self.channel_id, 1.5);
            SetRXAAMSQRun(self.channel_id, am as i32);

            // FM SQL measures discriminator noise: a higher operator setting
            // becomes a lower unmute threshold and therefore tighter SQL.
            SetRXAFMSQThreshold(self.channel_id, 10f64.powf(-2.0 * slider / 100.0));
            SetRXAFMSQRun(self.channel_id, fm as i32);
        }
    }

    fn apply_noise_blanker(&self) {
        let threshold = self.nb_threshold;
        let allowed = self.mode != DemodMode::Wfm;
        unsafe {
            SetEXTANBTau(self.channel_id, NB_TAU);
            SetEXTANBHangtime(self.channel_id, NB_HANGTIME);
            SetEXTANBAdvtime(self.channel_id, NB_ADVTIME);
            SetEXTANBThreshold(self.channel_id, threshold);
            SetEXTANBRun(
                self.channel_id,
                (allowed && self.nb_mode == NoiseBlankerMode::Nb1) as i32,
            );

            SetEXTNOBMode(self.channel_id, 0); // zero mode
            SetEXTNOBTau(self.channel_id, NB_TAU);
            SetEXTNOBHangtime(self.channel_id, NB_HANGTIME);
            SetEXTNOBAdvtime(self.channel_id, NB_ADVTIME);
            SetEXTNOBThreshold(self.channel_id, threshold);
            SetEXTNOBRun(
                self.channel_id,
                (allowed && self.nb_mode == NoiseBlankerMode::Nb2) as i32,
            );
            SetRXASNBAOutputBandwidth(
                self.channel_id,
                self.filter_low_hz as f64,
                self.filter_high_hz as f64,
            );
            SetRXASNBARun(
                self.channel_id,
                (allowed && self.nb_mode == NoiseBlankerMode::Nb3) as i32,
            );
        }
    }

    fn apply_anf(&self) {
        unsafe {
            SetRXAANFVals(
                self.channel_id,
                self.anf_taps,
                self.anf_delay,
                self.anf_gain,
                self.anf_leakage,
            );
            SetRXAANFRun(
                self.channel_id,
                (self.mode != DemodMode::Wfm && self.anf_enabled && self.audio_output_enabled)
                    as i32,
            );
            SetRXAANFPosition(self.channel_id, WDSP_NR_POSITION_POST_AGC);
        }
    }

    fn apply_noise_reduction(&mut self) {
        let level = self.noise_reduction_level.clamp(0.0, 100.0);
        let allowed = self.mode != DemodMode::Wfm && self.audio_output_enabled;
        let effective = effective_noise_reduction(self.noise_reduction_mode);
        let emnr_active = allowed && effective == NoiseReductionMode::Nr2;
        self.nnr_model_slot = None;
        unsafe {
            #[cfg(wdsp_has_nnr)]
            {
                let neural = matches!(
                    effective,
                    NoiseReductionMode::Nnr | NoiseReductionMode::NnrPremium
                );
                if neural && allowed {
                    let cw = matches!(self.mode, DemodMode::Cwl | DemodMode::Cwu);
                    let slot =
                        i32::from(cw) * 2 + i32::from(effective == NoiseReductionMode::NnrPremium);
                    SetRXANNRModel(self.channel_id, slot);
                    self.nnr_model_slot = Some(GetRXANNRModel(self.channel_id));
                    SetRXANNRMaskFloor(self.channel_id, -0.6 * level);
                }
                SetRXANNRRun(self.channel_id, (neural && allowed) as i32);
            }
            SetRXAANRVals(
                self.channel_id,
                self.anr_taps,
                self.anr_delay,
                self.anr_gain,
                self.anr_leakage,
            );
            SetRXAANRPosition(self.channel_id, WDSP_NR_POSITION_POST_AGC);
            SetRXAANRRun(
                self.channel_id,
                (allowed && matches!(self.noise_reduction_mode, NoiseReductionMode::Nr1)) as i32,
            );

            SetRXAEMNRPosition(self.channel_id, WDSP_NR_POSITION_POST_AGC);
            SetRXAEMNRgainMethod(self.channel_id, self.nr2_gain_method.wdsp_value());
            SetRXAEMNRnpeMethod(self.channel_id, self.nr2_npe_method.wdsp_value());
            SetRXAEMNRtrainZetaThresh(self.channel_id, WDSP_NR2_TRAIN_ZETA_THRESH);
            SetRXAEMNRtrainT2(self.channel_id, WDSP_NR2_TRAIN_T2);
            SetRXAEMNRaeRun(self.channel_id, 1);
            SetRXAEMNRpost2Taper(self.channel_id, nr2_taper_for_level(level));
            SetRXAEMNRpost2Nlevel(self.channel_id, nr2_nlevel_for_level(level));
            SetRXAEMNRpost2Factor(self.channel_id, nr2_factor_for_level(level));
            SetRXAEMNRpost2Rate(self.channel_id, nr2_rate_for_level(level));
            SetRXAEMNRpost2Run(
                self.channel_id,
                (emnr_active && self.nr2_post_filter_enabled && level >= 1.0) as i32,
            );
            SetRXAEMNRRun(self.channel_id, emnr_active as i32);

            #[cfg(wdsp_has_rnnr_sbnr)]
            {
                SetRXARNNRPosition(self.channel_id, WDSP_NR_POSITION_POST_AGC);
                SetRXARNNRRun(
                    self.channel_id,
                    (allowed && matches!(self.noise_reduction_mode, NoiseReductionMode::Nr3))
                        as i32,
                );

                SetRXASBNRreductionAmount(self.channel_id, nr4_reduction_amount_for_level(level));
                SetRXASBNRsmoothingFactor(self.channel_id, nr4_smoothing_factor_for_level(level));
                SetRXASBNRwhiteningFactor(self.channel_id, WDSP_NR4_WHITENING_FACTOR);
                SetRXASBNRnoiseRescale(self.channel_id, nr4_noise_rescale_for_level(level));
                SetRXASBNRpostFilterThreshold(self.channel_id, nr4_post_threshold_for_level(level));
                SetRXASBNRnoiseScalingType(self.channel_id, WDSP_NR4_NOISE_SCALING_TYPE);
                SetRXASBNRPosition(self.channel_id, WDSP_NR_POSITION_POST_AGC);
                SetRXASBNRRun(
                    self.channel_id,
                    (allowed && matches!(self.noise_reduction_mode, NoiseReductionMode::Nr4))
                        as i32,
                );
            }
        }
    }
}

impl Drop for WdspRxEngine {
    fn drop(&mut self) {
        if self.input_sample_rate_hz != 0 {
            prepare_channel_close(
                self.channel_id,
                self.input_buffer.len(),
                &mut self.output_buffer,
            );
            unsafe {
                if self.nb_initialized {
                    destroy_anbEXT(self.channel_id);
                    destroy_nobEXT(self.channel_id);
                }
                SetChannelState(self.channel_id, 0, 1);
                CloseChannel(self.channel_id);
            }
        }
    }
}

// ── TX Engine ────────────────────────────────────────────────────────────────

// 240 samples per DUC IQ packet (from P2 protocol spec)
pub const DUC_IQ_SAMPLES_PER_PACKET: usize = 240;

// CFC default frequency bands (Hz) — same as pihpsdr transmitter.c
const CFC_FREQS: [f64; 10] = [
    50.0, 100.0, 200.0, 500.0, 1000.0, 1500.0, 2500.0, 3000.0, 5000.0, 8000.0,
];

pub struct WdspTxEngine {
    signal_capture: Option<crate::tx_signal_capture::Producer>,
    channel_id: i32,
    channel_open: bool,
    lifecycle_managed: bool,
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    owner_lease: Option<native_owner::Lease>,
    mode: DemodMode,
    mic_gain_db: f64,
    filter_low_hz: i32,
    filter_high_hz: i32,
    tx_fft_size: u32,
    tx_low_latency: bool,
    tx_active: bool,
    flush_failed: bool,
    input_buffer: Vec<f64>,
    output_buffer: Vec<f64>,
    pending_mic: VecDeque<f64>,
    pub pending_iq: VecDeque<f32>,
    tx_eq_enabled: bool,
    tx_eq_bands: [i32; 11],
    cfc_enabled: bool,
    cfc_precomp_db: f64,
    cfc_bands: [f64; 10],
    phase_rotator_enabled: bool,
    phase_rotator_auto: bool,
    phase_rotator_corner_hz: f64,
    pure_signal_enabled: bool,
    pure_signal_auto_calibrate: bool,
    pure_signal_tx_reference: VecDeque<f64>,
    pure_signal_rx_feedback: VecDeque<f64>,
    two_tone_enabled: bool,
    two_tone_freq1_hz: f64,
    two_tone_freq2_hz: f64,
    two_tone_level_db: f64,
    two_tone_invert_lsb: bool,
    two_tone_delay_ms: u16,
    two_tone_started_at: Option<Instant>,
    two_tone_second_active: bool,
    noise_gate_enabled: bool,
    noise_gate_threshold_db: f64,
    dexp_initialized: bool,
    dexp_enabled: bool,
    dexp_threshold_db: f64,
    dexp_expansion_db: f64,
    speech_processor_enabled: bool,
    speech_processor_gain_db: f64,
    cessb_enabled: bool,
    last_input_peak: f32,
    last_output_peak: f32,
    total_input_samples: u64,
    total_output_pairs: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct TxDspDiagnostics {
    pub input_peak: f32,
    pub output_peak: f32,
    pub total_input_samples: u64,
    pub total_output_pairs: u64,
    pub pending_mic_floats: usize,
    pub pending_iq_floats: usize,
    pub mic_peak_db: f64,
    pub mic_avg_db: f64,
    pub comp_peak_db: f64,
    pub comp_avg_db: f64,
    pub alc_peak_db: f64,
    pub alc_avg_db: f64,
    pub alc_gain_db: f64,
    pub out_peak_db: f64,
    pub out_avg_db: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct PureSignalDiagnostics {
    pub state: PureSignalState,
    pub feedback_level: i32,
    pub calibration_count: i32,
    pub correcting: bool,
    pub max_tx: f64,
}

impl WdspTxEngine {
    /// Gated shared-owner exchange: exactly one block, with errors propagated
    /// instead of the legacy queue loop. Reuses the full installed DSP chain.
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    pub(crate) fn offline_render_block(
        &mut self,
        samples: &[f32],
    ) -> Result<[f32; 4096], saturn_bridge::puresignal::Fault> {
        use saturn_bridge::puresignal::Fault;
        if !self.tx_active
            || samples.len() != TX_MIC_SAMPLES_PER_DSP_BLOCK
            || samples.iter().any(|s| !s.is_finite())
        {
            return Err(Fault::InvalidConfig);
        }
        self.pending_mic.clear();
        self.pending_iq.clear();
        self.last_input_peak = samples.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        self.total_input_samples = self.total_input_samples.saturating_add(512);
        for (pair, sample) in self.input_buffer.chunks_exact_mut(2).zip(samples) {
            pair[0] = f64::from(*sample);
            pair[1] = 0.;
        }
        if self.dexp_initialized && self.dexp_active() {
            unsafe {
                xdexp(WDSP_DEXP_ID);
            }
        }
        let mut error = 0;
        unsafe {
            fexchange0(
                self.channel_id,
                self.input_buffer.as_ptr(),
                self.output_buffer.as_mut_ptr(),
                &mut error,
            );
        }
        if error != 0 || self.output_buffer.iter().any(|s| !s.is_finite()) {
            return Err(Fault::NativeFailure);
        }
        self.last_output_peak = self
            .output_buffer
            .iter()
            .fold(0.0f32, |p, s| p.max((*s as f32).abs()));
        self.total_output_pairs = self
            .total_output_pairs
            .saturating_add(WDSP_TX_OUTPUT_SAMPLES as u64);
        Ok(std::array::from_fn(|i| self.output_buffer[i] as f32))
    }
    pub fn new(model: &RadioModel) -> Self {
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        {
            Self::try_new(model).expect("native TX owner already selected")
        }
        #[cfg(not(feature = "offline-puresignal-owner-adapters"))]
        {
            Self::new_inner(model, false)
        }
    }
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    pub(crate) fn try_new(model: &RadioModel) -> Result<Self, saturn_bridge::puresignal::Fault> {
        Self::claimed_inner(model, false)
    }
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    pub(crate) fn new_shared_owner(
        model: &RadioModel,
    ) -> Result<Self, saturn_bridge::puresignal::Fault> {
        Self::claimed_inner(model, true)
    }
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    fn claimed_inner(
        model: &RadioModel,
        managed: bool,
    ) -> Result<Self, saturn_bridge::puresignal::Fault> {
        // Stubs own no native channel; parallel unit fixtures can remain
        // independent. Real legacy and managed constructors share ONE lease.
        #[cfg(not(saturn_bridge_stub_native))]
        let lease = Some(native_owner::Lease::acquire()?);
        #[cfg(saturn_bridge_stub_native)]
        let lease = None;
        let mut engine = Self::new_inner(model, managed);
        engine.owner_lease = lease;
        Ok(engine)
    }
    fn new_inner(model: &RadioModel, lifecycle_managed: bool) -> Self {
        let mut engine = Self {
            channel_id: WDSP_TX_CHANNEL,
            channel_open: false,
            lifecycle_managed,
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            owner_lease: None,
            mode: model.desired.mode,
            mic_gain_db: model.desired.tx_mic_gain_db,
            filter_low_hz: model.desired.tx_filter_low_hz,
            filter_high_hz: model.desired.tx_filter_high_hz,
            tx_fft_size: model.desired.tx_fft_size,
            tx_low_latency: model.desired.tx_low_latency,
            tx_active: false,
            flush_failed: false,
            // Match piHPSDR's Protocol 2 TX shape: 512 mic samples in,
            // 2048 IQ pairs out at 192 kHz.
            input_buffer: vec![0.0f64; TX_MIC_SAMPLES_PER_DSP_BLOCK * 2],
            output_buffer: vec![0.0f64; WDSP_TX_OUTPUT_SAMPLES * 2],
            pending_mic: VecDeque::new(),
            pending_iq: VecDeque::new(),
            tx_eq_enabled: false,
            tx_eq_bands: [0i32; 11],
            cfc_enabled: false,
            cfc_precomp_db: 0.0,
            cfc_bands: [0.0f64; 10],
            phase_rotator_enabled: model.desired.tx_phase_rotator_enabled
                && tx_phase_rotator_supported(model.desired.mode),
            phase_rotator_auto: model.desired.tx_phase_rotator_auto,
            phase_rotator_corner_hz: model.desired.tx_phase_rotator_corner_hz,
            pure_signal_enabled: model.desired.pure_signal_enabled,
            pure_signal_auto_calibrate: true,
            pure_signal_tx_reference: VecDeque::new(),
            pure_signal_rx_feedback: VecDeque::new(),
            signal_capture: None,
            two_tone_enabled: false,
            two_tone_freq1_hz: model.desired.tx_two_tone_freq1_hz,
            two_tone_freq2_hz: model.desired.tx_two_tone_freq2_hz,
            two_tone_level_db: model.desired.tx_two_tone_level_db,
            two_tone_invert_lsb: model.desired.tx_two_tone_invert_lsb,
            two_tone_delay_ms: model.desired.tx_two_tone_delay_ms,
            two_tone_started_at: None,
            two_tone_second_active: false,
            noise_gate_enabled: model.desired.tx_noise_gate_enabled,
            noise_gate_threshold_db: model.desired.tx_noise_gate_threshold_db,
            dexp_initialized: false,
            dexp_enabled: model.desired.tx_dexp_enabled,
            dexp_threshold_db: model.desired.tx_dexp_threshold_db,
            dexp_expansion_db: model.desired.tx_dexp_expansion_db,
            speech_processor_enabled: model.desired.tx_speech_processor_enabled,
            speech_processor_gain_db: model.desired.tx_speech_processor_gain_db,
            cessb_enabled: model.desired.tx_cessb_enabled,
            last_input_peak: 0.0,
            last_output_peak: 0.0,
            total_input_samples: 0,
            total_output_pairs: 0,
        };
        engine.open_channel();
        engine
    }

    fn open_channel(&mut self) {
        unsafe {
            OpenChannel(
                self.channel_id,
                TX_MIC_SAMPLES_PER_DSP_BLOCK as i32, // in_size
                WDSP_TX_DSP_SIZE as i32,             // dsp_size
                WDSP_AUDIO_RATE_HZ as i32,           // input_samplerate (mic = 48 kHz)
                WDSP_TX_DSP_RATE_HZ as i32,          // dsp_rate
                WDSP_TX_IQ_RATE_HZ as i32,           // output_samplerate (P2 TX IQ = 192 kHz)
                1,                                   // channel_type = TX
                0,                                   // state = stopped (don't run yet)
                0.010,
                0.025,
                0.0,
                0.010,
                1,
            );
            apply_channel_slew_timing(self.channel_id, self.mode);
            SetTXABandpassWindow(self.channel_id, 1);
            SetTXABandpassRun(self.channel_id, 1);
            // FPGA fir_compiler_0 (tx1024cfirImpulse.coe) already equalizes CIC droop;
            // WDSP's Orion P2 CFIR targets a different CIC and adds ~10.7 ms delay
            // (architecture doc §17 / §67 B2).
            SetTXACFIRRun(self.channel_id, 0);
            SetTXAAMSQThreshold(self.channel_id, self.noise_gate_threshold_db);
            SetTXAAMSQMutedGain(self.channel_id, -140.0);
            SetTXAAMSQRun(self.channel_id, self.noise_gate_enabled as i32);
            SetTXAALCAttack(self.channel_id, 1);
            SetTXAALCDecay(self.channel_id, 10);
            SetTXAALCMaxGain(self.channel_id, 0.0);
            SetTXAALCSt(self.channel_id, 1);
            SetTXALevelerAttack(self.channel_id, 1);
            SetTXALevelerDecay(self.channel_id, 500);
            SetTXALevelerTop(self.channel_id, 8.0);
            // Match piHPSDR: leveler only runs when CFC is enabled
            SetTXALevelerSt(self.channel_id, self.cfc_enabled as i32);
            SetTXAPreGenMode(self.channel_id, 0);
            SetTXAPreGenToneMag(self.channel_id, 0.0);
            SetTXAPreGenToneFreq(self.channel_id, 0.0);
            SetTXAPreGenRun(self.channel_id, 0);
            SetTXAPanelRun(self.channel_id, 1);
            SetTXAPanelSelect(self.channel_id, 2); // use mic I channel (left)
            SetTXAPostGenRun(self.channel_id, 0);
            SetTXAPanelGain1(self.channel_id, panel_gain_for_volume_db(self.mic_gain_db));
            SetTXAPHROTCorner(self.channel_id, self.phase_rotator_corner_hz);
            #[cfg(wdsp_has_phrot_auto)]
            SetTXAPHROTAutoMode(self.channel_id, self.phase_rotator_auto as i32);
            SetTXAPHROTRun(self.channel_id, self.phase_rotator_enabled as i32);
            SetTXAEQRun(self.channel_id, 0);
            SetTXACompressorGain(self.channel_id, self.speech_processor_gain_db);
            SetTXACompressorRun(
                self.channel_id,
                (self.speech_processor_enabled && tx_voice_processing_supported(self.mode)) as i32,
            );
            SetTXAosctrlRun(
                self.channel_id,
                (self.cessb_enabled
                    && self.speech_processor_enabled
                    && tx_voice_processing_supported(self.mode)) as i32,
            );
            TXASetNC(self.channel_id, self.tx_fft_size as i32);
            TXASetMP(self.channel_id, self.tx_low_latency as i32);
            SetTXABandpassFreqs(
                self.channel_id,
                self.filter_low_hz as f64,
                self.filter_high_hz as f64,
            );
            SetTXAMode(self.channel_id, wdsp_tx_mode(self.mode));

            // CFC — initialize with flat profile, disabled
            let gains = [0.0f64; 10];
            let post_eq = [0.0f64; 10];
            SetTXACFCOMPprofile(
                self.channel_id,
                10,
                CFC_FREQS.as_ptr(),
                gains.as_ptr(),
                post_eq.as_ptr(),
            );
            SetTXACFCOMPPosition(self.channel_id, 0);
            SetTXACFCOMPPrecomp(self.channel_id, 0.0);
            SetTXACFCOMPPeqRun(self.channel_id, 0);
            SetTXACFCOMPPrePeq(self.channel_id, 0.0);
            SetTXACFCOMPRun(self.channel_id, 0);

            // Two-tone test generator — configure Thetis-style continuous two-tone, leave disabled
            SetTXAPostGenMode(self.channel_id, 1);
            SetTXAPostGenTTMag(
                self.channel_id,
                two_tone_magnitude(0.0),
                two_tone_magnitude(0.0),
            );
            let (freq1_hz, freq2_hz) = signed_two_tone_freqs(
                self.mode,
                self.two_tone_invert_lsb,
                self.two_tone_freq1_hz,
                self.two_tone_freq2_hz,
            );
            SetTXAPostGenTTFreq(self.channel_id, freq1_hz, freq2_hz);
            SetTXAPostGenRun(self.channel_id, 0);

            SetPSMox(self.channel_id, 0);
            if !self.lifecycle_managed {
                SetPSFeedbackRate(self.channel_id, WDSP_TX_IQ_RATE_HZ as i32);
                SetPSHWPeak(self.channel_id, WDSP_PS_SATURN_HW_PEAK);
                SetPSMoxDelay(self.channel_id, 0.2);
                SetPSTXDelay(self.channel_id, 150.0e-9);
                SetPSLoopDelay(self.channel_id, 0.0);
                SetPSControl(self.channel_id, 1, 0, 0, 0);
            }
        }
        self.channel_open = true;
        self.apply_dexp();
        if !self.lifecycle_managed {
            self.apply_pure_signal_enabled(self.pure_signal_enabled);
        }
    }

    /// Fully close and recreate the native TX channel. This is stronger than
    /// clearing Rust-side queues: WDSP filters, delay lines, meters, and ALC
    /// state live behind the FFI boundary and otherwise survive an MOX cycle.
    pub fn recreate_channel(&mut self, model: &RadioModel) {
        if self.dexp_initialized {
            unsafe {
                destroy_dexp(WDSP_DEXP_ID);
            }
            self.dexp_initialized = false;
        }
        if self.channel_open {
            prepare_channel_close(
                self.channel_id,
                self.input_buffer.len(),
                &mut self.output_buffer,
            );
            unsafe {
                SetPSMox(self.channel_id, 0);
                SetChannelState(self.channel_id, 0, 1);
                CloseChannel(self.channel_id);
            }
            self.channel_open = false;
        }
        // `channel_open` is false before assignment, so dropping the old Rust
        // value cannot close the newly opened replacement channel.
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        let lease = self.owner_lease.take();
        let replacement = Self::new_inner(model, self.lifecycle_managed);
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        let replacement = {
            let mut replacement = replacement;
            replacement.owner_lease = lease;
            replacement
        };
        *self = replacement;
    }

    pub fn sync_model(&mut self, model: &RadioModel) {
        // Preserve the transition for downstream mode-dependent settings;
        // comparing again after updating self.mode always reports unchanged.
        let mode_changed = model.desired.mode != self.mode;
        if mode_changed {
            self.mode = model.desired.mode;
            unsafe {
                SetTXAMode(self.channel_id, wdsp_tx_mode(self.mode));
            }
            apply_channel_slew_timing(self.channel_id, self.mode);
            self.apply_dexp();
            self.apply_speech_processing();
        }

        if model.desired.tx_filter_low_hz != self.filter_low_hz
            || model.desired.tx_filter_high_hz != self.filter_high_hz
        {
            self.filter_low_hz = model.desired.tx_filter_low_hz;
            self.filter_high_hz = model.desired.tx_filter_high_hz;
            unsafe {
                SetTXABandpassFreqs(
                    self.channel_id,
                    self.filter_low_hz as f64,
                    self.filter_high_hz as f64,
                );
            }
        }

        if (model.desired.tx_mic_gain_db - self.mic_gain_db).abs() > f64::EPSILON {
            self.mic_gain_db = model.desired.tx_mic_gain_db;
            unsafe {
                SetTXAPanelGain1(self.channel_id, panel_gain_for_volume_db(self.mic_gain_db));
            }
        }

        if model.desired.tx_eq_enabled != self.tx_eq_enabled
            || model.desired.tx_eq_bands != self.tx_eq_bands
        {
            self.tx_eq_enabled = model.desired.tx_eq_enabled;
            self.tx_eq_bands = model.desired.tx_eq_bands;
            unsafe {
                SetTXAGrphEQ10(self.channel_id, self.tx_eq_bands.as_mut_ptr());
                SetTXAEQRun(self.channel_id, self.tx_eq_enabled as i32);
            }
        }

        if model.desired.cfc_enabled != self.cfc_enabled
            || (model.desired.cfc_precomp_db - self.cfc_precomp_db).abs() > f64::EPSILON
            || model.desired.cfc_bands != self.cfc_bands
        {
            self.cfc_enabled = model.desired.cfc_enabled;
            self.cfc_precomp_db = model.desired.cfc_precomp_db;
            self.cfc_bands = model.desired.cfc_bands;
            let post_eq = [0.0f64; 10];
            unsafe {
                SetTXACFCOMPprofile(
                    self.channel_id,
                    10,
                    CFC_FREQS.as_ptr(),
                    self.cfc_bands.as_ptr(),
                    post_eq.as_ptr(),
                );
                SetTXACFCOMPPrecomp(self.channel_id, self.cfc_precomp_db);
                SetTXACFCOMPPeqRun(self.channel_id, self.cfc_enabled as i32);
                SetTXACFCOMPRun(self.channel_id, self.cfc_enabled as i32);
                // Leveler only runs when CFC is active (matches piHPSDR)
                SetTXALevelerSt(self.channel_id, self.cfc_enabled as i32);
            }
        }

        let phase_rotator_enabled = model.desired.tx_phase_rotator_enabled
            && tx_phase_rotator_supported(model.desired.mode);
        if phase_rotator_enabled != self.phase_rotator_enabled
            || model.desired.tx_phase_rotator_auto != self.phase_rotator_auto
            || (model.desired.tx_phase_rotator_corner_hz - self.phase_rotator_corner_hz).abs()
                > f64::EPSILON
        {
            self.phase_rotator_enabled = phase_rotator_enabled;
            self.phase_rotator_auto = model.desired.tx_phase_rotator_auto;
            self.phase_rotator_corner_hz = model.desired.tx_phase_rotator_corner_hz;
            unsafe {
                SetTXAPHROTCorner(self.channel_id, self.phase_rotator_corner_hz);
                #[cfg(wdsp_has_phrot_auto)]
                SetTXAPHROTAutoMode(self.channel_id, self.phase_rotator_auto as i32);
                SetTXAPHROTRun(self.channel_id, self.phase_rotator_enabled as i32);
            }
        }

        if !self.lifecycle_managed && model.desired.pure_signal_enabled != self.pure_signal_enabled
        {
            self.apply_pure_signal_enabled(model.desired.pure_signal_enabled);
        }

        if model.desired.tx_noise_gate_enabled != self.noise_gate_enabled
            || (model.desired.tx_noise_gate_threshold_db - self.noise_gate_threshold_db).abs()
                > f64::EPSILON
        {
            self.noise_gate_enabled = model.desired.tx_noise_gate_enabled;
            self.noise_gate_threshold_db = model.desired.tx_noise_gate_threshold_db;
            unsafe {
                SetTXAAMSQThreshold(self.channel_id, self.noise_gate_threshold_db);
                SetTXAAMSQRun(self.channel_id, self.noise_gate_enabled as i32);
            }
        }

        if model.desired.tx_dexp_enabled != self.dexp_enabled
            || (model.desired.tx_dexp_threshold_db - self.dexp_threshold_db).abs() > f64::EPSILON
            || (model.desired.tx_dexp_expansion_db - self.dexp_expansion_db).abs() > f64::EPSILON
        {
            self.dexp_enabled = model.desired.tx_dexp_enabled;
            self.dexp_threshold_db = model.desired.tx_dexp_threshold_db;
            self.dexp_expansion_db = model.desired.tx_dexp_expansion_db;
            self.apply_dexp();
        }

        if model.desired.tx_speech_processor_enabled != self.speech_processor_enabled
            || (model.desired.tx_speech_processor_gain_db - self.speech_processor_gain_db).abs()
                > f64::EPSILON
            || model.desired.tx_cessb_enabled != self.cessb_enabled
        {
            self.speech_processor_enabled = model.desired.tx_speech_processor_enabled;
            self.speech_processor_gain_db = model.desired.tx_speech_processor_gain_db;
            self.cessb_enabled = model.desired.tx_cessb_enabled;
            self.apply_speech_processing();
        }

        if model.desired.tx_fft_size != self.tx_fft_size
            || model.desired.tx_low_latency != self.tx_low_latency
        {
            self.tx_fft_size = model.desired.tx_fft_size;
            self.tx_low_latency = model.desired.tx_low_latency;
            unsafe {
                TXASetNC(self.channel_id, self.tx_fft_size as i32);
                TXASetMP(self.channel_id, self.tx_low_latency as i32);
            }
        }

        if model.desired.two_tone_enabled != self.two_tone_enabled {
            self.two_tone_enabled = model.desired.two_tone_enabled;
            self.two_tone_started_at = self.two_tone_enabled.then(Instant::now);
            self.two_tone_second_active =
                self.two_tone_enabled && model.desired.tx_two_tone_delay_ms == 0;
            unsafe {
                SetTXAPostGenRun(self.channel_id, self.two_tone_enabled as i32);
            }
        }

        if (model.desired.tx_two_tone_freq1_hz - self.two_tone_freq1_hz).abs() > f64::EPSILON
            || (model.desired.tx_two_tone_freq2_hz - self.two_tone_freq2_hz).abs() > f64::EPSILON
            || model.desired.tx_two_tone_invert_lsb != self.two_tone_invert_lsb
            || mode_changed
        {
            self.two_tone_freq1_hz = model.desired.tx_two_tone_freq1_hz;
            self.two_tone_freq2_hz = model.desired.tx_two_tone_freq2_hz;
            self.two_tone_invert_lsb = model.desired.tx_two_tone_invert_lsb;
            let (freq1_hz, freq2_hz) = signed_two_tone_freqs(
                self.mode,
                self.two_tone_invert_lsb,
                self.two_tone_freq1_hz,
                self.two_tone_freq2_hz,
            );
            unsafe {
                SetTXAPostGenTTFreq(self.channel_id, freq1_hz, freq2_hz);
            }
        }

        if (model.desired.tx_two_tone_level_db - self.two_tone_level_db).abs() > f64::EPSILON
            || model.desired.tx_two_tone_delay_ms != self.two_tone_delay_ms
            || model.desired.two_tone_enabled != self.two_tone_enabled
        {
            self.two_tone_level_db = model.desired.tx_two_tone_level_db;
            self.two_tone_delay_ms = model.desired.tx_two_tone_delay_ms;
            if self.two_tone_enabled {
                self.apply_two_tone_magnitudes();
            }
        } else if self.two_tone_enabled {
            self.apply_two_tone_magnitudes();
        }
    }

    fn apply_two_tone_magnitudes(&mut self) {
        let mag = two_tone_magnitude(self.two_tone_level_db);
        let second_ready = self.two_tone_delay_ms == 0
            || self
                .two_tone_started_at
                .map(|started| {
                    started.elapsed() >= Duration::from_millis(u64::from(self.two_tone_delay_ms))
                })
                .unwrap_or(false);
        if second_ready != self.two_tone_second_active {
            self.two_tone_second_active = second_ready;
        }
        unsafe {
            SetTXAPostGenTTMag(
                self.channel_id,
                mag,
                if self.two_tone_second_active {
                    mag
                } else {
                    0.0
                },
            );
        }
    }

    fn apply_dexp(&mut self) {
        if self.dexp_enabled && !self.dexp_initialized {
            let threshold = db_to_linear(self.dexp_threshold_db);
            let expansion_ratio = db_to_linear(self.dexp_expansion_db);
            let buffer = self.input_buffer.as_mut_ptr();
            unsafe {
                create_dexp(
                    WDSP_DEXP_ID,
                    0,
                    TX_MIC_SAMPLES_PER_DSP_BLOCK as i32,
                    buffer,
                    buffer,
                    WDSP_AUDIO_RATE_HZ as i32,
                    0.020,
                    0.005,
                    0.100,
                    0.250,
                    expansion_ratio,
                    db_to_linear(-2.0),
                    threshold,
                    1024,
                    1,
                    500.0,
                    1500.0,
                    1,
                    0,
                    0,
                    0.0,
                    None,
                    0,
                    TX_MIC_SAMPLES_PER_DSP_BLOCK as i32,
                    WDSP_AUDIO_RATE_HZ as i32,
                    0.0,
                    0.020,
                );
            }
            self.dexp_initialized = true;
        }
        if self.dexp_initialized {
            unsafe {
                SetDEXPAttackThreshold(WDSP_DEXP_ID, db_to_linear(self.dexp_threshold_db));
                SetDEXPExpansionRatio(WDSP_DEXP_ID, db_to_linear(self.dexp_expansion_db));
                SetDEXPRun(WDSP_DEXP_ID, self.dexp_active() as i32);
            }
        }
    }

    fn dexp_active(&self) -> bool {
        self.dexp_enabled && tx_voice_processing_supported(self.mode)
    }

    fn apply_speech_processing(&self) {
        let processor_active =
            self.speech_processor_enabled && tx_voice_processing_supported(self.mode);
        unsafe {
            SetTXACompressorGain(self.channel_id, self.speech_processor_gain_db);
            SetTXACompressorRun(self.channel_id, processor_active as i32);
            // WDSP requires its speech processor ahead of the overshoot
            // controller. Fail closed if CESSB was requested without it.
            SetTXAosctrlRun(
                self.channel_id,
                (processor_active && self.cessb_enabled) as i32,
            );
        }
    }

    fn clear_tx_buffers(&mut self) {
        self.pending_mic.clear();
        self.pending_iq.clear();
        self.input_buffer.fill(0.0);
        self.output_buffer.fill(0.0);
        self.last_input_peak = 0.0;
        self.last_output_peak = 0.0;
        self.total_input_samples = 0;
        self.total_output_pairs = 0;
    }

    /// Enable or disable the TX DSP chain. PTT is a control-plane event for
    /// the remote bridge; the stop path uses the bounded fed flush (a few ms,
    /// Phase 0B B1 §2.1) — never the ~100 ms `dmode = 1` wait, which
    /// single-threaded always times out into WDSP's force-reset path and
    /// reproduces the zero-TX-IQ-after-first-MOX bug (B1 spec §3 item 2).
    pub fn set_active(&mut self, active: bool) {
        if active == self.tx_active {
            return;
        }
        self.tx_active = active;
        if active {
            self.clear_tx_buffers();
            if self.dexp_initialized {
                unsafe {
                    flush_dexp(WDSP_DEXP_ID);
                }
            }
            unsafe {
                SetChannelState(self.channel_id, 1, 0);
            } // run, no wait
        } else {
            // Stop the channel per WDSP Guide §3.2/§3.3 with a fed down-slew.
            // INV-1: SetPSMox(0) precedes the state-0 transition (Guide
            // §6.3.20 NOTE); do_unkey already ordered it, this is defensive.
            unsafe {
                SetPSMox(self.channel_id, 0);
                SetChannelState(self.channel_id, 0, 0);
            }
            let input_len = self.input_buffer.len();
            let flushed = feed_slew_flush_blocks(
                self.channel_id,
                input_len,
                &mut self.output_buffer,
                SLEW_FLUSH_BLOCKS_TX,
            );
            if !flushed {
                // RF-relevant path: force a full native-channel recreate on
                // the next arm rather than transmitting from a channel whose
                // ring-buffer accounting may be inconsistent.
                self.flush_failed = true;
                eprintln!(
                    "saturn-bridge: TX channel down-slew flush did not complete within {SLEW_FLUSH_BLOCKS_TX} blocks; channel will be recreated on next arm"
                );
            }
            // INV-2: flush output was written only into output_buffer and is
            // never forwarded; clear every queue so no stale IQ survives.
            self.clear_tx_buffers();
            self.two_tone_enabled = false;
            self.two_tone_started_at = None;
            self.two_tone_second_active = false;
        }
    }

    /// True when the last stop-path flush failed and the native channel must
    /// be recreated before the next transmission (B1 §2.1 fallback).
    pub fn needs_recreate(&self) -> bool {
        self.flush_failed
    }

    fn feed_puresignal_reset_blocks(&mut self) {
        let mut tx = vec![0.0f64; WDSP_PS_FEEDBACK_BLOCK_SAMPLES * 2];
        let mut rx = vec![0.0f64; WDSP_PS_FEEDBACK_BLOCK_SAMPLES * 2];
        for _ in 0..7 {
            unsafe {
                pscc(
                    self.channel_id,
                    WDSP_PS_FEEDBACK_BLOCK_SAMPLES as i32,
                    tx.as_mut_ptr(),
                    rx.as_mut_ptr(),
                );
            }
        }
    }

    fn apply_pure_signal_enabled(&mut self, enabled: bool) {
        self.pure_signal_enabled = enabled;
        self.pure_signal_tx_reference.clear();
        self.pure_signal_rx_feedback.clear();
        unsafe {
            SetPSMox(self.channel_id, 0);
            SetPSControl(self.channel_id, 1, 0, 0, 0);
        }
        self.feed_puresignal_reset_blocks();
        if enabled {
            unsafe {
                SetPSControl(
                    self.channel_id,
                    0,
                    (!self.pure_signal_auto_calibrate) as i32,
                    self.pure_signal_auto_calibrate as i32,
                    0,
                );
            }
        }
    }

    pub fn set_puresignal_mox(&mut self, active: bool) {
        unsafe {
            SetPSMox(self.channel_id, (self.pure_signal_enabled && active) as i32);
        }
    }

    pub fn reset_puresignal(&mut self) {
        if !self.pure_signal_enabled {
            return;
        }
        unsafe {
            SetPSControl(self.channel_id, 1, 0, 0, 0);
        }
        self.feed_puresignal_reset_blocks();
        unsafe {
            SetPSControl(
                self.channel_id,
                0,
                (!self.pure_signal_auto_calibrate) as i32,
                self.pure_signal_auto_calibrate as i32,
                0,
            );
        }
    }

    pub fn push_puresignal_feedback(
        &mut self,
        tx_reference: &[f64],
        rx_feedback: &[f64],
    ) -> Option<PureSignalDiagnostics> {
        if !self.pure_signal_enabled {
            return None;
        }
        let float_count = tx_reference.len().min(rx_feedback.len()) & !1;
        self.pure_signal_tx_reference
            .extend(tx_reference[..float_count].iter().copied());
        self.pure_signal_rx_feedback
            .extend(rx_feedback[..float_count].iter().copied());

        let block_floats = WDSP_PS_FEEDBACK_BLOCK_SAMPLES * 2;
        let mut processed = false;
        while self.pure_signal_tx_reference.len() >= block_floats
            && self.pure_signal_rx_feedback.len() >= block_floats
        {
            let mut tx = vec![0.0; block_floats];
            let mut rx = vec![0.0; block_floats];
            drain_front_into(&mut self.pure_signal_tx_reference, &mut tx);
            drain_front_into(&mut self.pure_signal_rx_feedback, &mut rx);
            unsafe {
                pscc(
                    self.channel_id,
                    WDSP_PS_FEEDBACK_BLOCK_SAMPLES as i32,
                    tx.as_mut_ptr(),
                    rx.as_mut_ptr(),
                );
            }
            processed = true;
        }

        processed.then(|| self.puresignal_diagnostics())
    }

    pub fn puresignal_diagnostics(&self) -> PureSignalDiagnostics {
        let mut info = [0i32; 16];
        let mut max_tx = 0.0f64;
        unsafe {
            GetPSInfo(self.channel_id, info.as_mut_ptr());
            GetPSMaxTX(self.channel_id, &mut max_tx);
        }
        let correcting = info[14] != 0;
        let state = if !self.pure_signal_enabled {
            PureSignalState::Off
        } else if correcting {
            PureSignalState::Correcting
        } else if matches!(info[15], 2..=7) {
            PureSignalState::Calibrating
        } else {
            PureSignalState::Waiting
        };
        PureSignalDiagnostics {
            state,
            feedback_level: info[4],
            calibration_count: info[5],
            correcting,
            max_tx,
        }
    }

    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn observe_correction(
        &self,
        input: &crate::correction_monitor::Input,
        model: &RadioModel,
        keyed: bool,
    ) {
        if self.channel_open {
            input.capture(self.channel_id, model, keyed);
        }
    }

    /// Snapshot with the existing acquisition owner's confirmed Auto ATT gain.
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn observe_correction_with_attenuation(
        &self,
        input: &crate::correction_monitor::Input,
        model: &RadioModel,
        keyed: bool,
        attenuation: Option<u8>,
    ) {
        if self.channel_open {
            input.capture_with_attenuation(
                self.channel_id,
                model,
                keyed,
                attenuation.unwrap_or(model.desired.pure_signal_attenuation_db),
            );
        }
    }

    /// Push mono mic audio samples (f32, normalized ±1.0) through the TX DSP
    /// chain. IQ output is accumulated in `self.pending_iq`; callers should
    /// drain it in 240-sample (DUC_IQ_SAMPLES_PER_PACKET) batches.
    pub fn push_mic(&mut self, samples: &[f32]) {
        if !self.tx_active {
            return;
        }
        let input_peak = samples
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        self.last_input_peak = input_peak;
        self.total_input_samples = self
            .total_input_samples
            .saturating_add(samples.len() as u64);

        // Expand mono mic to stereo interleaved [L, R] where L=mic, R=0.0
        self.pending_mic
            .extend(samples.iter().flat_map(|&sample| [sample as f64, 0.0]));

        let needed = TX_MIC_SAMPLES_PER_DSP_BLOCK * 2;
        while self.pending_mic.len() >= needed {
            drain_front_into(&mut self.pending_mic, &mut self.input_buffer);

            if self.dexp_initialized && self.dexp_active() {
                unsafe {
                    xdexp(WDSP_DEXP_ID);
                }
            }

            let mut error = 0;
            unsafe {
                fexchange0(
                    self.channel_id,
                    self.input_buffer.as_ptr(),
                    self.output_buffer.as_mut_ptr(),
                    &mut error,
                );
            }

            if error != 0 {
                eprintln!("saturn-bridge: wdsp TX fexchange0 error {error}");
                continue;
            }
            if let Some(capture) = &self.signal_capture {
                capture.wdsp(&self.output_buffer);
            }

            // Output is interleaved [I, Q] IQ pairs at TX sample rate
            let mut output_peak = 0.0f32;
            for sample_pair in self.output_buffer.chunks_exact(2) {
                let i_sample = sample_pair[0] as f32;
                let q_sample = sample_pair[1] as f32;
                output_peak = output_peak.max(i_sample.abs()).max(q_sample.abs());
                self.pending_iq.push_back(i_sample); // I
                self.pending_iq.push_back(q_sample); // Q
            }
            self.last_output_peak = output_peak;
            self.total_output_pairs = self
                .total_output_pairs
                .saturating_add(WDSP_TX_OUTPUT_SAMPLES as u64);
        }
    }

    pub(crate) fn set_signal_capture(
        &mut self,
        capture: Option<crate::tx_signal_capture::Producer>,
    ) {
        self.signal_capture = capture;
    }

    /// Actual DSP mode; requested changes may be deferred until the next arm.
    pub(crate) fn monitor_mode(&self) -> DemodMode {
        self.mode
    }

    pub fn diagnostics(&self) -> TxDspDiagnostics {
        unsafe {
            TxDspDiagnostics {
                input_peak: self.last_input_peak,
                output_peak: self.last_output_peak,
                total_input_samples: self.total_input_samples,
                total_output_pairs: self.total_output_pairs,
                pending_mic_floats: self.pending_mic.len(),
                pending_iq_floats: self.pending_iq.len(),
                mic_peak_db: GetTXAMeter(self.channel_id, TXA_MIC_PK),
                mic_avg_db: GetTXAMeter(self.channel_id, TXA_MIC_AV),
                comp_peak_db: GetTXAMeter(self.channel_id, TXA_COMP_PK),
                comp_avg_db: GetTXAMeter(self.channel_id, TXA_COMP_AV),
                alc_peak_db: GetTXAMeter(self.channel_id, TXA_ALC_PK),
                alc_avg_db: GetTXAMeter(self.channel_id, TXA_ALC_AV),
                alc_gain_db: GetTXAMeter(self.channel_id, TXA_ALC_GAIN),
                out_peak_db: GetTXAMeter(self.channel_id, TXA_OUT_PK),
                out_avg_db: GetTXAMeter(self.channel_id, TXA_OUT_AV),
            }
        }
    }

    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.tx_active
    }
}

fn two_tone_magnitude(level_db: f64) -> f64 {
    0.49999 * 10f64.powf(level_db.clamp(-40.0, 0.0) / 20.0)
}

fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

fn mode_inverts_two_tone(mode: DemodMode) -> bool {
    matches!(mode, DemodMode::Lsb | DemodMode::DigL | DemodMode::Cwl)
}

fn signed_two_tone_freqs(
    mode: DemodMode,
    invert_lsb: bool,
    freq1_hz: f64,
    freq2_hz: f64,
) -> (f64, f64) {
    if invert_lsb && mode_inverts_two_tone(mode) {
        (-freq1_hz, -freq2_hz)
    } else {
        (freq1_hz, freq2_hz)
    }
}

impl Drop for WdspTxEngine {
    fn drop(&mut self) {
        if self.dexp_initialized {
            unsafe {
                destroy_dexp(WDSP_DEXP_ID);
            }
            self.dexp_initialized = false;
        }
        if self.channel_open {
            prepare_channel_close(
                self.channel_id,
                self.input_buffer.len(),
                &mut self.output_buffer,
            );
            unsafe {
                SetChannelState(self.channel_id, 0, 1);
                CloseChannel(self.channel_id);
            }
            self.channel_open = false;
        }
    }
}

// ── Helper functions ─────────────────────────────────────────────────────────

pub fn wdsp_mode(mode: DemodMode) -> i32 {
    match mode {
        DemodMode::Lsb => 0,
        DemodMode::Usb => 1,
        // WDSP implements DSB as the SSB/panel path with a symmetric passband:
        // `SetRXAMode(RXA_DSB)` enables no demodulator, so the I-only panel
        // output doubles as the double-sideband product detector. This mirrors
        // Thetis (Console/radio.cs + Source/wdsp/RXA.c), which does the same.
        DemodMode::Dsb => 2,
        DemodMode::Cwl => 3,
        DemodMode::Cwu => 4,
        DemodMode::Fm => 5,
        DemodMode::Wfm => {
            if wbfm_supported() {
                12
            } else {
                5
            }
        }
        DemodMode::Am => 6,
        DemodMode::DigU => 7,
        DemodMode::DigL => 9,
        DemodMode::Sam => 10,
        DemodMode::Unknown => 1,
    }
}

pub(crate) fn effective_noise_reduction(mode: NoiseReductionMode) -> NoiseReductionMode {
    match mode {
        NoiseReductionMode::Nr3 | NoiseReductionMode::Nr4 if !cfg!(wdsp_has_rnnr_sbnr) => {
            NoiseReductionMode::Nr2
        }
        NoiseReductionMode::Nnr | NoiseReductionMode::NnrPremium if !cfg!(wdsp_has_nnr) => {
            NoiseReductionMode::Nr2
        }
        mode => mode,
    }
}

pub(crate) fn noise_reduction_capabilities() -> String {
    let mut modes = vec!["OFF", "NR1", "NR2"];
    if cfg!(wdsp_has_rnnr_sbnr) {
        modes.extend(["NR3", "NR4"]);
    }
    if cfg!(wdsp_has_nnr) {
        modes.extend(["NNR", "NNR_PREMIUM"]);
    }
    modes.join(",")
}

pub const fn wbfm_supported() -> bool {
    cfg!(wdsp_has_wbfm)
}

fn speech_squelch_supported_for_mode(mode: DemodMode) -> bool {
    matches!(
        mode,
        DemodMode::Usb | DemodMode::Lsb | DemodMode::DigU | DemodMode::DigL
    )
}

fn am_squelch_supported_for_mode(mode: DemodMode) -> bool {
    matches!(mode, DemodMode::Am | DemodMode::Sam | DemodMode::Dsb)
}

fn rx_dsp_rate_for_mode(mode: DemodMode) -> u32 {
    if mode == DemodMode::Fm || (mode == DemodMode::Wfm && wbfm_supported()) {
        192_000
    } else {
        WDSP_AUDIO_RATE_HZ
    }
}

fn channel_slew_timing(mode: DemodMode) -> (f64, f64, f64, f64) {
    if matches!(mode, DemodMode::Cwl | DemodMode::Cwu) {
        (0.0, 0.010, 0.0, 0.010)
    } else {
        (0.010, 0.025, 0.0, 0.010)
    }
}

fn apply_channel_slew_timing(channel: i32, mode: DemodMode) {
    let (tdelayup, tslewup, tdelaydown, tslewdown) = channel_slew_timing(mode);
    unsafe {
        SetChannelTDelayUp(channel, tdelayup);
        SetChannelTSlewUp(channel, tslewup);
        SetChannelTDelayDown(channel, tdelaydown);
        SetChannelTSlewDown(channel, tslewdown);
    }
}

fn wdsp_tx_mode(mode: DemodMode) -> i32 {
    if mode == DemodMode::Wfm {
        5
    } else {
        wdsp_mode(mode)
    }
}

fn tx_voice_processing_supported(mode: DemodMode) -> bool {
    matches!(
        mode,
        DemodMode::Usb
            | DemodMode::Lsb
            | DemodMode::Am
            | DemodMode::Sam
            | DemodMode::Dsb
            | DemodMode::Fm
    )
}

fn tx_phase_rotator_supported(mode: DemodMode) -> bool {
    !matches!(mode, DemodMode::DigU | DemodMode::DigL)
}

fn panel_gain_for_volume_db(volume_db: f64) -> f64 {
    let clamped = volume_db.clamp(-40.0, 12.0);
    if clamped <= -39.5 {
        0.0
    } else {
        10.0f64.powf(0.05 * clamped)
    }
}

fn nr2_nlevel_for_level(level_percent: f64) -> f64 {
    level_percent.clamp(0.0, 100.0) * 0.3
}

fn nr2_factor_for_level(level_percent: f64) -> f64 {
    level_percent.clamp(0.0, 100.0) * 0.3
}

fn nr2_rate_for_level(level_percent: f64) -> f64 {
    level_percent.clamp(0.0, 100.0) * 0.1
}

fn nr2_taper_for_level(level_percent: f64) -> i32 {
    (4.0 + level_percent.clamp(0.0, 100.0) * 0.16).round() as i32
}

#[allow(dead_code)]
fn nr4_reduction_amount_for_level(level_percent: f64) -> f32 {
    (level_percent.clamp(0.0, 100.0) * 0.2) as f32
}

#[allow(dead_code)]
fn nr4_smoothing_factor_for_level(level_percent: f64) -> f32 {
    (level_percent.clamp(0.0, 100.0) * 0.4) as f32
}

#[allow(dead_code)]
fn nr4_noise_rescale_for_level(level_percent: f64) -> f32 {
    (level_percent.clamp(0.0, 100.0) * 0.04) as f32
}

#[allow(dead_code)]
fn nr4_post_threshold_for_level(level_percent: f64) -> f32 {
    (-10.0 + level_percent.clamp(0.0, 100.0) * 0.14) as f32
}

#[cfg(test)]
mod tests {
    use super::{
        am_squelch_supported_for_mode, channel_slew_timing, mic_rmatch_ring_size,
        normalize_audio_frame_float_count, nr2_factor_for_level, nr2_nlevel_for_level,
        nr2_rate_for_level, nr2_taper_for_level, nr4_post_threshold_for_level,
        nr4_reduction_amount_for_level, panel_gain_for_volume_db, rx_dsp_rate_for_mode,
        speech_squelch_supported_for_mode, tx_voice_processing_supported, wbfm_supported,
        wdsp_mode, wdsp_tx_mode, MicRateMatcher, WdspRxEngine, WdspTxEngine, WDSP_AUDIO_RATE_HZ,
    };
    use crate::radio_model::{DemodMode, PureSignalState, RadioModel};

    #[cfg(all(feature = "managed-puresignal", not(saturn_bridge_stub_native)))]
    #[test]
    #[ignore = "serial real-WDSP close test; no devices or RF"]
    fn rx_and_legacy_tx_close_advance_and_observe_completed_native_flush() {
        unsafe extern "C" {
            fn fftw_set_timelimit(seconds: f64);
            fn saturn_channel_flush_complete(channel: i32) -> i32;
        }
        unsafe {
            fftw_set_timelimit(0.01);
        }
        let model = RadioModel::new(2, 7_200_000, 0, 384, 24, 2048, true, 4096, true);
        let mut rx = WdspRxEngine::new(&model).unwrap();
        super::prepare_channel_close(rx.channel_id, rx.input_buffer.len(), &mut rx.output_buffer);
        assert_eq!(unsafe { saturn_channel_flush_complete(rx.channel_id) }, 1);
        drop(rx);
        let mut tx = WdspTxEngine::new(&model);
        unsafe {
            super::SetChannelState(tx.channel_id, 1, 0);
        }
        super::prepare_channel_close(tx.channel_id, tx.input_buffer.len(), &mut tx.output_buffer);
        assert_eq!(unsafe { saturn_channel_flush_complete(tx.channel_id) }, 1);
        drop(tx);
    }
    #[test]
    fn noise_reduction_capabilities_match_the_effective_native_algorithm() {
        use crate::radio_model::NoiseReductionMode::*;
        let capabilities = super::noise_reduction_capabilities();
        for mode in [Off, Nr1, Nr2, Nr3, Nr4, Nnr, NnrPremium] {
            let available = capabilities.split(',').any(|name| name == mode.to_string());
            assert_eq!(available, super::effective_noise_reduction(mode) == mode);
        }
    }

    #[cfg(saturn_bridge_stub_native)]
    #[test]
    fn rx_audio_demand_keeps_metering_and_discards_partial_audio_on_resume() {
        let model = RadioModel::new(2, 7_200_000, 0, 384, 24, 2048, true, 4096, true);
        let mut engine = WdspRxEngine::new(&model).unwrap();
        let samples = vec![0.25; engine.input_buffer.len()];
        let packet_length = engine.output_buffer.len() * 2;
        engine.set_audio_frame_float_count(packet_length);
        engine.process_iq(&samples, |_| panic!("only half a packet supplied"));
        assert!(engine.audio_frame_fill > 0);
        engine.set_audio_output_enabled(false);
        assert_eq!(engine.audio_frame_fill, 0);
        for _ in 0..3 {
            engine.process_iq(&samples, |_| panic!("unrequested audio emitted"));
        }
        assert!(engine.last_meter_dbm.unwrap().is_finite());
        assert_eq!(engine.performance.exchange.count(), 4);
        assert_eq!(engine.performance.audio_frames, 0);
        engine.set_audio_output_enabled(true);
        let mut frames = 0;
        engine.process_iq(&samples, |_| frames += 1);
        assert_eq!(frames, 0, "pre-resume packet tail survived");
        engine.process_iq(&samples, |_| frames += 1);
        assert_eq!(frames, 1);
    }

    #[cfg(wdsp_has_nnr)]
    #[test]
    #[cfg_attr(
        not(saturn_bridge_stub_native),
        ignore = "serial native RX test; no devices or RF"
    )]
    fn nnr_models_follow_quality_and_voice_cw_mode() {
        #[cfg(not(saturn_bridge_stub_native))]
        {
            unsafe extern "C" {
                fn fftw_set_timelimit(seconds: f64);
            }
            unsafe {
                fftw_set_timelimit(0.01);
            }
        }
        use crate::radio_model::NoiseReductionMode;
        let mut model = RadioModel::new(2, 7_200_000, 0, 384, 24, 2048, true, 4096, true);
        let mut engine = WdspRxEngine::new(&model).unwrap();
        for (mode, nr, slot) in [
            (DemodMode::Usb, NoiseReductionMode::Nnr, 0),
            (DemodMode::Lsb, NoiseReductionMode::NnrPremium, 1),
            (DemodMode::Cwu, NoiseReductionMode::Nnr, 2),
            (DemodMode::Cwl, NoiseReductionMode::NnrPremium, 3),
        ] {
            model.desired.mode = mode;
            model.desired.rx_noise_reduction_mode = nr;
            engine.sync_model(&model).unwrap();
            assert_eq!(engine.nnr_model_slot(), Some(slot));
            let samples = vec![0.001; engine.input_buffer.len()];
            engine.process_iq(&samples, |audio| {
                assert!(audio.iter().all(|v| v.is_finite()))
            });
        }
        engine.set_audio_output_enabled(false);
        assert_eq!(engine.nnr_model_slot(), None);
        engine.set_audio_output_enabled(true);
        assert_eq!(engine.nnr_model_slot(), Some(3));
    }

    #[test]
    fn nr2_level_scale_matches_midpoint_defaults() {
        assert!((nr2_nlevel_for_level(50.0) - 15.0).abs() < 1.0e-12);
        assert!((nr2_factor_for_level(50.0) - 15.0).abs() < 1.0e-12);
        assert!((nr2_rate_for_level(50.0) - 5.0).abs() < 1.0e-12);
        assert_eq!(nr2_taper_for_level(50.0), 12);
    }

    #[test]
    fn mic_rmatch_ring_uses_prefill_as_half_full_setpoint() {
        assert_eq!(mic_rmatch_ring_size(2_048), 4_096);
        assert_eq!(mic_rmatch_ring_size(960), 1_920);
        assert_eq!(mic_rmatch_ring_size(1), 1_024);
    }

    #[test]
    fn mic_rmatch_native_lifecycle_preserves_a_bounded_ring() {
        let mut matcher = MicRateMatcher::new(2_048);
        matcher.feed(&vec![0.25; 2_048]);
        let mut block = Vec::new();
        for _ in 0..4 {
            assert!(!matcher.take_block(&mut block));
            assert_eq!(block.len(), 512);
        }
        let running = matcher.diags();
        assert_eq!(running.underflows, 0);
        assert_eq!(running.overflows, 0);
        assert_eq!(running.ringsize, 4_096);
        assert!(running.nring > 0 && running.nring < running.ringsize);

        matcher.reset();
        let reset = matcher.diags();
        assert_eq!(reset.underflows, 0);
        assert_eq!(reset.overflows, 0);
        assert_eq!(reset.nring, reset.ringsize / 2);
    }

    #[test]
    fn nr4_level_scale_matches_midpoint_defaults() {
        assert!((nr4_reduction_amount_for_level(50.0) - 10.0).abs() < f32::EPSILON);
        assert!((nr4_post_threshold_for_level(50.0) + 3.0).abs() < f32::EPSILON);
    }

    #[test]
    fn panel_gain_supports_positive_monitor_gain() {
        assert!((panel_gain_for_volume_db(0.0) - 1.0).abs() < 1.0e-12);
        assert!(panel_gain_for_volume_db(12.0) > 3.9);
    }

    #[test]
    fn wbfm_uses_mode_twelve_and_192k_dsp_when_supported() {
        let expected_mode = if wbfm_supported() { 12 } else { 5 };
        let expected_rate = if wbfm_supported() {
            192_000
        } else {
            WDSP_AUDIO_RATE_HZ
        };
        assert_eq!(wdsp_mode(DemodMode::Wfm), expected_mode);
        assert_eq!(rx_dsp_rate_for_mode(DemodMode::Wfm), expected_rate);
    }

    #[test]
    fn narrow_fm_alone_uses_192k_dsp_rate() {
        assert_eq!(rx_dsp_rate_for_mode(DemodMode::Fm), 192_000);
        for mode in [
            DemodMode::Usb,
            DemodMode::Lsb,
            DemodMode::Cwu,
            DemodMode::Cwl,
            DemodMode::Am,
            DemodMode::Sam,
            DemodMode::Dsb,
            DemodMode::DigU,
            DemodMode::DigL,
            DemodMode::Unknown,
        ] {
            assert_eq!(rx_dsp_rate_for_mode(mode), WDSP_AUDIO_RATE_HZ);
        }
    }

    #[test]
    fn channel_slew_timing_is_shorter_only_for_cw() {
        assert_eq!(
            channel_slew_timing(DemodMode::Cwl),
            (0.0, 0.010, 0.0, 0.010)
        );
        assert_eq!(
            channel_slew_timing(DemodMode::Cwu),
            (0.0, 0.010, 0.0, 0.010)
        );
        assert_eq!(
            channel_slew_timing(DemodMode::Usb),
            (0.010, 0.025, 0.0, 0.010)
        );
    }

    #[test]
    fn speech_squelch_is_limited_to_supported_voice_demodulators() {
        assert!(speech_squelch_supported_for_mode(DemodMode::Usb));
        assert!(speech_squelch_supported_for_mode(DemodMode::Lsb));
        assert!(!speech_squelch_supported_for_mode(DemodMode::Am));
        assert!(!speech_squelch_supported_for_mode(DemodMode::Dsb));
        assert!(!speech_squelch_supported_for_mode(DemodMode::Fm));
        assert!(!speech_squelch_supported_for_mode(DemodMode::Wfm));
        assert!(!speech_squelch_supported_for_mode(DemodMode::Cwu));
    }

    #[test]
    fn dsb_uses_am_signal_squelch() {
        assert!(am_squelch_supported_for_mode(DemodMode::Am));
        assert!(am_squelch_supported_for_mode(DemodMode::Sam));
        assert!(am_squelch_supported_for_mode(DemodMode::Dsb));
        assert!(!am_squelch_supported_for_mode(DemodMode::Usb));
    }

    #[test]
    fn tx_voice_processing_excludes_digital_cw_and_wide_fm_modes() {
        for mode in [
            DemodMode::Usb,
            DemodMode::Lsb,
            DemodMode::Am,
            DemodMode::Sam,
            DemodMode::Dsb,
            DemodMode::Fm,
        ] {
            assert!(tx_voice_processing_supported(mode));
        }
        for mode in [
            DemodMode::DigU,
            DemodMode::DigL,
            DemodMode::Cwu,
            DemodMode::Cwl,
            DemodMode::Wfm,
        ] {
            assert!(!tx_voice_processing_supported(mode));
        }
    }

    #[test]
    fn dsb_maps_to_wdsp_dsb_with_symmetric_defaults() {
        // WDSP RXA_DSB and TXA_DSB are both 2; Thetis drives DSB the same way.
        assert_eq!(wdsp_mode(DemodMode::Dsb), 2);
        assert_eq!(wdsp_tx_mode(DemodMode::Dsb), 2);
        assert_eq!(rx_dsp_rate_for_mode(DemodMode::Dsb), WDSP_AUDIO_RATE_HZ);
        assert_eq!(DemodMode::Dsb.default_filter_band(), (-3300, 3300));
        assert_eq!(DemodMode::Dsb.default_tx_filter_band(), (-3300, 3300));
        assert_eq!(format!("{}", DemodMode::Dsb), "DSB");
    }

    #[test]
    fn dsb_accepts_suppressed_carrier_tci_alias() {
        for text in ["DSB", "dsb", "DSB-SC", "dsb-sc"] {
            assert_eq!(DemodMode::from_tci(text), DemodMode::Dsb, "{text}");
        }
        assert_eq!(DemodMode::from_tci(" dsb-fc "), DemodMode::Am);
        assert_eq!(wdsp_tx_mode(DemodMode::from_tci("DSB-FC")), 6);
    }

    #[test]
    fn audio_frame_float_count_normalization_clamps_and_evens() {
        assert_eq!(normalize_audio_frame_float_count(0), 256);
        assert_eq!(normalize_audio_frame_float_count(256), 256);
        assert_eq!(normalize_audio_frame_float_count(511), 510);
        assert_eq!(normalize_audio_frame_float_count(512), 512);
        assert_eq!(normalize_audio_frame_float_count(100_000), 8192);
    }

    #[cfg(saturn_bridge_stub_native)]
    #[test]
    fn rx_staging_preserves_blocks_across_fragmented_input_without_allocating_frames() {
        let model = RadioModel::new(2, 7_200_000, 0, 384, 24, 2048, true, 4096, true);
        let mut engine = WdspRxEngine::new(&model).expect("RX engine");
        let output_block_floats = engine.output_buffer.len();
        let packet_floats = output_block_floats * 2;
        assert_eq!(
            engine.set_audio_frame_float_count(packet_floats),
            packet_floats
        );
        let input_block_floats = engine.input_buffer.len();
        let mut frame_lengths = Vec::new();

        engine.process_iq(&vec![0.25; input_block_floats - 1], |frame| {
            frame_lengths.push(frame.len());
        });
        assert!(frame_lengths.is_empty());
        assert_eq!(engine.input_buffer_fill, input_block_floats - 1);

        engine.process_iq(&[0.25], |frame| frame_lengths.push(frame.len()));
        assert!(frame_lengths.is_empty());
        assert_eq!(engine.input_buffer_fill, 0);
        assert_eq!(engine.audio_frame_fill, output_block_floats);

        engine.process_iq(&vec![0.25; input_block_floats], |frame| {
            frame_lengths.push(frame.len());
        });
        assert_eq!(frame_lengths, vec![packet_floats]);
        assert_eq!(engine.input_buffer_fill, 0);
        assert_eq!(engine.audio_frame_fill, 0);
    }

    #[cfg(saturn_bridge_stub_native)]
    #[test]
    fn input_gap_resume_clears_partial_packets_without_native_state_changes() {
        let model = RadioModel::new(2, 7_200_000, 0, 384, 24, 2048, true, 4096, true);
        let mut engine = WdspRxEngine::new(&model).expect("RX engine");
        unsafe {
            super::saturn_wdsp_stub_reset_channel_state_calls();
        }
        engine.input_buffer_fill = 10;
        engine.audio_frame_fill = 10;
        engine.input_buffer.fill(0.5);
        engine.output_buffer.fill(0.5);
        assert!(engine.restart_after_input_gap());
        assert_eq!(engine.input_buffer_fill, 0);
        assert_eq!(engine.audio_frame_fill, 0);
        assert!(engine.input_buffer.iter().all(|s| *s == 0.0));
        assert!(engine.output_buffer.iter().all(|s| *s == 0.0));
        assert_eq!(
            unsafe { super::saturn_wdsp_stub_channel_state_call_count() },
            0
        );
        assert_eq!(unsafe { super::saturn_wdsp_stub_dmode_one_call_count() }, 0);
    }

    #[cfg(not(saturn_bridge_stub_native))]
    #[test]
    #[ignore = "native WDSP lifecycle test; run alone under an external timeout"]
    fn native_rx_reconnect_after_idle_keeps_producing_audio() {
        crate::fftw_wisdom::import_configured();
        eprintln!("native RX: opening channel");
        let model = RadioModel::new(2, 7_200_000, 0, 384, 24, 2048, true, 4096, true);
        let mut engine = WdspRxEngine::new(&model).expect("RX engine");
        eprintln!("native RX: channel open");
        let input = vec![0.01f32; engine.input_buffer.len()];
        for cycle in 0..30 {
            eprintln!("native RX: idle/resume cycle {cycle}");
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(engine.restart_after_input_gap(), "cycle {cycle}");
            let mut frames = 0;
            for _ in 0..32 {
                engine.process_iq(&input, |audio| {
                    assert!(audio.iter().all(|sample| sample.is_finite()));
                    frames += 1;
                });
            }
            assert!(frames > 0, "no audio on cycle {cycle}");
        }
    }

    #[test]
    fn puresignal_feedback_block_reaches_calibration_engine() {
        let mut model = RadioModel::new(2, 14_200_000, 0, 192, 24, 2048, true, 4096, true);
        model.desired.pure_signal_enabled = true;
        let mut engine = WdspTxEngine::new(&model);
        engine.set_puresignal_mox(true);

        let tx_reference = vec![0.05f64; 2048];
        let rx_feedback = vec![0.04f64; 2048];
        let status = engine
            .push_puresignal_feedback(&tx_reference, &rx_feedback)
            .expect("complete PureSignal block");

        assert_ne!(status.state, PureSignalState::Off);
        engine.set_puresignal_mox(false);

        model.desired.pure_signal_enabled = false;
        engine.recreate_channel(&model);
        assert!(!engine.is_active());
        engine.set_active(true);
        engine.push_mic(&vec![0.0; super::TX_MIC_SAMPLES_PER_DSP_BLOCK]);
        let restarted = engine.diagnostics();
        assert_eq!(
            restarted.total_input_samples,
            super::TX_MIC_SAMPLES_PER_DSP_BLOCK as u64
        );
        assert_eq!(
            restarted.total_output_pairs,
            super::WDSP_TX_OUTPUT_SAMPLES as u64
        );
    }
}
