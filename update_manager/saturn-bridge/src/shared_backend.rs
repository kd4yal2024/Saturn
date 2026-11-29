//! Explicit shared startup/runtime; the legacy TX scheduler is never spawned.
//! RF/topology permission and timing limits remain explicit, unqualified inputs.
use crate::{
    config::{BridgeConfig, RadioBackend},
    p2::session::{P2Event, P2Session},
    radio_model::{RadioModel, TxPhase},
    rx_continuity::{ClockStage, EpochEvidence, Gap, Input, P2Sequence, Publisher, Source, Stream},
    rx_worker::{AudioControls, Settings, Workers},
    sync_ext::MutexExt,
    tci::{TciCommand, TciFrontend},
    tx_audio::TxAudioIngress,
    tx_thread::production_owner::{self, Options, Radio},
    xdma_rx::OperationalRxSession,
    xdma_tx_radio::DirectXdmaTxRadio,
};
use saturn_bridge::puresignal::Fault;
use std::{
    error::Error,
    sync::atomic::Ordering,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

fn fault_error(fault: Fault) -> std::io::Error {
    std::io::Error::other(format!("shared owner: {fault:?}"))
}
enum Acquisition {
    P2(Arc<P2Session>),
    Direct(OperationalRxSession),
}
#[cfg(test)]
fn trace_step(label: &str, started: Instant) {
    let elapsed = started.elapsed();
    if elapsed > Duration::from_millis(5) {
        eprintln!(
            "runtime fixture slow step={label} us={}",
            elapsed.as_micros()
        );
    }
}
// Only the external I/O boundary is replaceable. Tests use this SAME startup,
// receive, stop/restoration and join orchestration, not a fixture owner loop.
trait RuntimeIo {
    fn open(
        &mut self,
        config: &mut BridgeConfig,
        backend: RadioBackend,
        model: &Arc<Mutex<RadioModel>>,
    ) -> Result<(Radio, Acquisition), Box<dyn Error>>;
    fn stop_requested(&self) -> bool;
    fn start_receive(&mut self, _acquisition: &mut Acquisition) -> Result<(), Box<dyn Error>> {
        Ok(())
    }
    #[cfg(test)]
    fn continuity_ready(&mut self, _history: &Arc<crate::rx_continuity::History>) {}
    fn started(&mut self, _runtime: &production_owner::Runtime, _front: &Arc<TciFrontend>) {}
    fn before_receive(&mut self, _acquisition: &mut Acquisition) -> Result<bool, Box<dyn Error>> {
        Ok(true)
    }
    fn joined(&mut self, _runtime: &production_owner::Runtime) {}
    fn wait_for_input(&mut self, wait: Option<Duration>) {
        if let Some(wait) = wait {
            std::thread::sleep(wait);
        }
    }
}

pub(crate) fn acquisition_wait(requires_drain: bool) -> Option<Duration> {
    (!requires_drain).then_some(Duration::from_millis(1))
}
struct HardwareIo;
#[cfg(all(test, not(saturn_bridge_stub_native)))]
#[path = "shared_backend_tests.rs"]
mod runtime_tests;
impl RuntimeIo for HardwareIo {
    fn open(
        &mut self,
        config: &mut BridgeConfig,
        backend: RadioBackend,
        model: &Arc<Mutex<RadioModel>>,
    ) -> Result<(Radio, Acquisition), Box<dyn Error>> {
        match backend {
            RadioBackend::P2 => {
                let p2 = Arc::new(P2Session::bind_shared(config.clone(), model)?);
                p2.shared_receive_keepalive(&model.lock_unpoisoned())?;
                Ok((Radio::P2(p2.clone()), Acquisition::P2(p2)))
            }
            RadioBackend::Xdma => {
                let radio = Arc::new(DirectXdmaTxRadio::open_shared(
                    config.tx_power_meter_scale,
                    model.clone(),
                )?);
                config.remote_tx_rf_enabled &= radio.rf_tx_qualified();
                let desired = model.lock_unpoisoned().desired.clone();
                let rx = OperationalRxSession::prepare(
                    desired.iq_center_hz,
                    desired.rx_antenna,
                    desired.rx_attenuation_db,
                )?;
                Ok((Radio::Direct(radio), Acquisition::Direct(rx)))
            }
        }
    }
    fn start_receive(&mut self, acquisition: &mut Acquisition) -> Result<(), Box<dyn Error>> {
        if let Acquisition::Direct(rx) = acquisition {
            rx.start()?;
        }
        Ok(())
    }
    fn stop_requested(&self) -> bool {
        crate::P2_STOP_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
    }
}
pub(crate) fn run(
    config: BridgeConfig,
    backend: RadioBackend,
    options: Options,
) -> Result<(), Box<dyn Error>> {
    let ready = std::env::var_os(if backend == RadioBackend::Xdma {
        "SATURN_BRIDGE_XDMA_READY_PATH"
    } else {
        "SATURN_BRIDGE_SHARED_READY_PATH"
    })
    .map(std::path::PathBuf::from)
    .unwrap_or_else(|| {
        std::path::PathBuf::from(if backend == RadioBackend::Xdma {
            "/run/saturn-bridge/xdma-ready.json"
        } else {
            "/run/saturn-bridge/shared-ready.json"
        })
    });
    let perf = std::env::var_os("SATURN_BRIDGE_PERF_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/run/saturn-bridge/perf.json"));
    let label = if backend == RadioBackend::Xdma {
        "xdma"
    } else {
        "p2"
    };
    crate::xdma_telemetry::record_shared_review_status(&ready, label, "starting", None)?;
    crate::xdma_telemetry::record_shared_review_status(&perf, label, "starting", None)?;
    let _signals = crate::P2SignalGuard::install()?;
    let result = run_inner(config, backend, options, &ready, &perf, &mut HardwareIo);
    let phase = if result.is_ok() { "stopped" } else { "failed" };
    for path in [&ready, &perf] {
        let _ = crate::xdma_telemetry::record_shared_review_status(path, label, phase, None);
    }
    result
}
fn run_inner<I: RuntimeIo>(
    config: BridgeConfig,
    backend: RadioBackend,
    options: Options,
    ready: &std::path::Path,
    perf: &std::path::Path,
    io: &mut I,
) -> Result<(), Box<dyn Error>> {
    run_inner_with_state_store(
        config,
        backend,
        options,
        ready,
        perf,
        io,
        crate::rx_state::RxStateStore::from_env(),
    )
}

// The store is injectable so runtime tests never change process-wide settings
// or read/write an operator's configured receive-state directory.
fn run_inner_with_state_store<I: RuntimeIo>(
    mut config: BridgeConfig,
    backend: RadioBackend,
    options: Options,
    ready: &std::path::Path,
    perf: &std::path::Path,
    io: &mut I,
    rx_state_store: Option<crate::rx_state::RxStateStore>,
) -> Result<(), Box<dyn Error>> {
    let startup_origin = Instant::now();
    let startup_us = || startup_origin.elapsed().as_micros();
    if backend == RadioBackend::Xdma {
        config.rx_ddc_index = 6;
        config.ddc0_adc = 0;
        config.ddc0_sample_rate_khz = 384;
        config.max_client_ddc0_sample_rate_khz = 384;
        config.ddc0_sample_size_bits = 24;
    }
    if config.rx_ddc_index < 2 {
        return Err(std::io::Error::other("shared startup reserves DDC0/1 for feedback").into());
    }
    let model = Arc::new(Mutex::new(RadioModel::new(
        config.rx_ddc_index,
        config.ddc0_frequency_hz,
        config.ddc0_adc,
        config.ddc0_sample_rate_khz,
        config.ddc0_sample_size_bits,
        config.rx_fft_size,
        config.rx_low_latency,
        config.tx_fft_size,
        config.tx_low_latency,
    )));
    {
        let mut m = model.lock_unpoisoned();
        m.desired.running = true;
        m.desired.tx_enabled = false;
        m.desired.tx_phase = TxPhase::Rx;
        m.desired.tx_drive = m.desired.tx_drive.min(options.max_watts);
        m.desired.pure_signal_attenuation_db = options.feedback_attenuation_db;
    }
    // Restore only GoldMarsh's allow-listed receive fields, before acquisition,
    // DSP or client admission. Never restore TX authority or PureSignal state.
    let rx_state_baseline = rx_state_store.as_ref().and_then(|store| {
        store.restore(&mut model.lock_unpoisoned(), &|hz| match backend {
            RadioBackend::Xdma => crate::xdma_rx::validate_frequency(hz).is_ok(),
            RadioBackend::P2 => crate::rx_state::generic_frequency_ok(hz),
        })
    });
    // PA data has a separate format; restoring it grants no output authority.
    // Derive it from the injected state store so fixtures cannot read host data.
    let _pa_saver = rx_state_store
        .as_ref()
        .map(|store| {
            crate::pa_calibration_state::Store::new(store.path().parent().unwrap().to_owned())
                .start(model.clone())
        })
        .transpose()?;
    let initial_receive = model.lock_unpoisoned().desired.clone();
    config.ddc0_frequency_hz = initial_receive.iq_center_hz;
    let (radio, mut acquisition) = io.open(&mut config, backend, &model)?;
    let io_prepared_us = startup_us();
    let acquisition_identity = match &acquisition {
        Acquisition::Direct(rx) => Some(rx.identity().clone()),
        Acquisition::P2(_) => None,
    };
    config.remote_tx_rf_enabled &= options.managed_rf_permitted;
    let (frontend, commands) = TciFrontend::reserve_shared_startup(&config, model.clone(), true)?;
    let frontend = Arc::new(frontend);
    // Reuse the Legacy observer: acquisition only copies into its lock-free
    // latest-IQ ring; FFT work stays outside the acquisition/TX owner loops.
    let spectrum_ring = Arc::new(crate::display_spectrum::LatestIqRing::new(u64::from(
        initial_receive.iq_center_hz,
    )));
    let _spectrum_worker = crate::display_spectrum::SpectrumWorker::spawn(
        frontend.clone(),
        spectrum_ring.clone(),
        u32::from(config.ddc0_sample_rate_khz) * 1000,
    )?;
    let _correction_worker = crate::correction_monitor::Worker::optional(
        frontend.clone(),
        match backend {
            RadioBackend::P2 => "P2",
            RadioBackend::Xdma => "DirectXdma",
        },
    )?;
    if _correction_worker.is_some() {
        frontend.set_correction_monitor_available();
    }
    let monitor_input = (std::env::var("SATURN_PS_LIVE_MONITOR").as_deref() == Ok("1"))
        .then(crate::rf_monitor::Input::new);
    let _rf_monitor = monitor_input
        .as_ref()
        .map(|input| crate::rf_monitor::Worker::spawn(frontend.clone(), input.clone()))
        .transpose()?;
    let mut publisher = Publisher::new()?;
    Arc::get_mut(&mut publisher.history)
        .expect("unshared RX history")
        .audio_trace = crate::rx_audio_trace::Trace::start(backend)?;
    let _recorder = crate::rx_replay::Recorder::optional(publisher.history.clone())?;
    let continuity_ready_us = startup_us();
    #[cfg(test)]
    io.continuity_ready(&publisher.history);
    let mut audio_controls = AudioControls::default();
    let mut workers = Workers::spawn(
        Settings {
            epoch: 1,
            audio_epoch: 1,
            model: model.lock_unpoisoned().clone(),
            receiving: false,
            audio: false,
            headphones: false,
            dsp: false,
            raw_iq: false,
            spectrum: false,
            audio_controls,
        },
        publisher.history.clone(),
        frontend.clone(),
        spectrum_ring.clone(),
        match &radio {
            Radio::Direct(radio) => Some(radio.clone()),
            Radio::P2(_) => None,
        },
    )?;
    let rx_workers_ready_us = startup_us();
    let mut runtime = production_owner::spawn(
        radio.clone(),
        frontend.clone(),
        model.clone(),
        config.tx_audio_source,
        options,
        config.remote_tx_rf_enabled,
        config.high_priority_period,
    )
    .map_err(fault_error)?;
    let native_owner_ready_us = startup_us();
    if let Some(input) = monitor_input {
        let _ = runtime.ingress.rf_monitor.set(input);
        frontend.set_rf_monitor_available();
    }
    // RAII flush also covers startup failures and acquisition-error shutdown.
    let _rx_state_saver = rx_state_store
        .map(|store| crate::rx_state::RxStateSaver::spawn(store, model.clone(), rx_state_baseline));
    // After spawn, every failure must reach the cooperative stop loop. Joining
    // before acquisition restoration would deadlock successful cleanup.
    let attached = match &mut acquisition {
        Acquisition::P2(p2) => p2.attach_managed_feedback(
            runtime.link.clone(),
            runtime.ingress.clone(),
            model.clone(),
            runtime.origin,
        ),
        Acquisition::Direct(rx) => rx
            .attach_managed_feedback(
                runtime.link.clone(),
                runtime.ingress.clone(),
                runtime.origin,
            )
            .map_err(std::io::Error::other),
    };
    // No parallel legacy audio or command consumer. SATP gets the same ingress.
    let (unused_legacy_commands, _unused_receiver) = mpsc::channel();
    let satp = attached.and_then(|()| {
        crate::satp::SatpRuntime::start(
            &config,
            model.clone(),
            TxAudioIngress::shared(runtime.ingress.clone()),
            unused_legacy_commands,
        )
        .map_err(std::io::Error::other)
    });
    let (_satp, mut terminal_error): (_, Option<Box<dyn Error>>) = match satp {
        Ok(satp) => (Some(satp), None),
        Err(error) => (None, Some(error.into())),
    };
    let mut admitted = false;
    let mut stopping = terminal_error.is_some();
    if stopping {
        runtime.request_stop();
    }
    io.started(&runtime, &frontend);
    let mut first_iq_us = None;
    let mut logged_startup = false;
    let mut last_state = Instant::now();
    let mut published_desired = None;
    let mut last_keepalive = Instant::now();
    let mut last_health = Instant::now();
    let mut last_status = Instant::now();
    let mut status_rx_frames = 0u64;
    let mut iq = Vec::with_capacity(8192);
    let mut received_frames = 0u64;
    let mut received_pairs = 0u64;
    let mut p2_sequence = P2Sequence::default();
    let mut epoch = 1u64;
    let mut audio_epoch = epoch;
    let mut stream_key = None;
    let mut dsp_key = None;
    let mut passband_key = None;
    let mut new_epoch = true;
    let mut applied_after = None;
    let mut pending_gap = None;
    let mut pending_boundary = true;
    let mut acquisition_generation = 1u64;
    let mut rx_performance = crate::xdma_telemetry::SharedRxPerformance::default();
    let mut direct_applied = (
        initial_receive.iq_center_hz,
        initial_receive.rx_antenna,
        initial_receive.rx_attenuation_db,
    );
    // Start the Direct stream only after the receiver can drain DMA. The
    // FPGA register/reader transaction stays intact inside the RX session.
    // P2's existing RUN and keepalive sequence stays in the P2 adapter.
    let mut acquisition_started = backend == RadioBackend::P2;
    if !stopping {
        if io.stop_requested() {
            runtime.request_stop();
            stopping = true;
        } else {
            match io.start_receive(&mut acquisition) {
                Ok(()) => acquisition_started = true,
                Err(error) => {
                    terminal_error = Some(error);
                    runtime.request_stop();
                    stopping = true;
                }
            }
        }
    }
    let acquisition_started_us = match backend {
        RadioBackend::Xdma => startup_us(),
        RadioBackend::P2 => io_prepared_us,
    };
    loop {
        frontend.service_hardware_ptt(Instant::now());
        if io.stop_requested() && !stopping {
            workers.invalidate();
            runtime.request_stop();
            stopping = true;
        }
        if !stopping {
            if let Some(error) = workers.failure() {
                terminal_error = Some(std::io::Error::other(error).into());
                runtime.request_stop();
                stopping = true;
            }
        }
        if !admitted && runtime.ingress.startup_ready() && !stopping {
            match frontend.admit_shared_clients() {
                Ok(()) => admitted = true,
                Err(error) => {
                    terminal_error = Some(error.into());
                    runtime.request_stop();
                    stopping = true;
                }
            }
        }
        for _ in 0..16 {
            let Ok(command) = commands.try_recv() else {
                break;
            };
            receive_control(
                command,
                &frontend,
                &model,
                &runtime.ingress,
                &mut audio_controls,
            );
        }
        let mut snapshot = model.lock_unpoisoned().clone();
        if let Some(input) = runtime.ingress.rf_monitor.get() {
            input.configure(crate::rf_monitor::Settings::model(&snapshot));
        }
        let transmitting = snapshot.desired.tx_phase != TxPhase::Rx;
        let requested = (
            snapshot.desired.iq_center_hz,
            snapshot.desired.rx_antenna,
            snapshot.desired.rx_attenuation_db,
        );
        let key = (
            requested,
            snapshot.desired.ddc0_adc,
            snapshot.desired.rx_ddc_index,
            snapshot.desired.ddc0_sample_rate_khz,
            transmitting,
        );
        let processing = (
            snapshot.desired.mode,
            snapshot.desired.rx_fft_size,
            snapshot.desired.rx_low_latency,
        );
        let passband = (
            snapshot.desired.filter_low_hz,
            snapshot.desired.filter_high_hz,
        );
        let hardware_changed = stream_key != Some(key);
        let hard_boundary = hardware_changed || dsp_key != Some(processing);
        if hard_boundary || passband_key != Some(passband) {
            if hard_boundary {
                workers.invalidate();
            } else {
                // The IQ stream is physically continuous. Retain its replay
                // boundary, but let WDSP switch passbands on the running RX
                // channel and keep partial PCM/Opus frames from this tune.
                workers.invalidate_iq();
            }
            publisher.flush();
            if stream_key.is_some() {
                epoch = epoch.checked_add(1).expect("RX tuning epoch exhausted");
                pending_boundary = true;
            }
            if hard_boundary {
                audio_epoch = epoch;
            }
            stream_key = Some(key);
            dsp_key = Some(processing);
            passband_key = Some(passband);
            new_epoch |= hardware_changed;
            let mut current = model.lock_unpoisoned();
            clear_rx_observations(&mut current);
            clear_rx_observations(&mut snapshot);
        }
        frontend.set_tx_media_priority_active(transmitting);
        let demand = frontend.media_demand();
        let headphones =
            snapshot.desired.rx_headphones_available && snapshot.desired.rx_headphones_enabled;
        let receiving = !transmitting && !stopping;
        workers.configure(Settings {
            epoch,
            audio_epoch,
            model: RadioModel {
                desired: snapshot.desired.clone(),
                satp: Default::default(),
                observed: Default::default(),
            },
            receiving,
            audio: demand.audio_stream_enabled,
            headphones,
            dsp: demand.audio_stream_enabled
                || headphones
                || demand.iq_stream_enabled
                || demand.client_active,
            raw_iq: demand.raw_iq_stream_enabled,
            spectrum: demand.spectrum_stream_enabled,
            audio_controls,
        });
        let stream = Stream {
            backend,
            receiver: snapshot.desired.rx_ddc_index,
            generation: acquisition_generation,
            epoch,
            rate_hz: u32::from(snapshot.desired.ddc0_sample_rate_khz) * 1000,
            center_hz: snapshot.desired.iq_center_hz,
            epoch_evidence: match backend {
                RadioBackend::P2 => EpochEvidence::P2HostCommand,
                RadioBackend::Xdma => EpochEvidence::DirectRegisterWrite,
            },
        };
        let mut requires_drain = false;
        #[cfg(test)]
        let receive_started = Instant::now();
        let receive = (|| -> Result<(), Box<dyn Error>> {
            if !acquisition_started || !io.before_receive(&mut acquisition)? {
                return Ok(());
            }
            match &mut acquisition {
                Acquisition::P2(p2) => {
                    if receiving
                        && (new_epoch || last_keepalive.elapsed() >= config.high_priority_period)
                    {
                        last_keepalive = Instant::now();
                        if let Some(sent) = p2.shared_receive_keepalive(&snapshot)? {
                            if new_epoch {
                                applied_after = (epoch != 1).then_some(sent);
                                new_epoch = false;
                            }
                        }
                    }
                    let received = p2.recv_outcome()?;
                    // At 192 kHz, 119-pair feedback packets arrive faster
                    // than 1 kHz too. A consumed event is work, not an idle
                    // turn. The next receive retains the existing bounded
                    // socket wait and services restoration before reading.
                    requires_drain = received.consumed;
                    match received.event {
                        Some(P2Event::DdcIq(frame))
                            if frame.ddc_index == snapshot.desired.rx_ddc_index =>
                        {
                            first_iq_us.get_or_insert_with(startup_us);
                            received_frames = received_frames.saturating_add(1);
                            received_pairs =
                                received_pairs.saturating_add((frame.iq_samples.len() / 2) as u64);
                            let (observed, kernel) = received
                                .observation
                                .expect("decoded P2 input has a timestamp");
                            let source_gap = p2_sequence.observe(frame.sequence, observed);
                            match source_gap {
                                Ok(gap) => {
                                    if let Some(gap) = gap {
                                        record_source_gap(&publisher, gap);
                                        pending_gap = Some(gap);
                                        if gap == Gap::P2SequenceReset {
                                            workers.invalidate();
                                            publisher.flush();
                                            epoch = epoch
                                                .checked_add(1)
                                                .expect("RX tuning epoch exhausted");
                                            audio_epoch = epoch;
                                            acquisition_generation = acquisition_generation
                                                .checked_add(1)
                                                .expect("RX acquisition generation exhausted");
                                            pending_boundary = true;
                                            let mut current = model.lock_unpoisoned();
                                            clear_rx_observations(&mut current);
                                            clear_rx_observations(&mut snapshot);
                                        }
                                    }
                                    if receiving
                                        && !new_epoch
                                        && applied_after.is_none_or(|boundary| observed > boundary)
                                    {
                                        if publisher.push(
                                            Input {
                                                stream: Stream {
                                                    generation: acquisition_generation,
                                                    epoch,
                                                    ..stream
                                                },
                                                source: Source::P2 {
                                                    first: frame.sequence,
                                                    last: frame.sequence,
                                                },
                                                observed,
                                                clock: if kernel {
                                                    ClockStage::P2KernelIngress
                                                } else {
                                                    ClockStage::P2SocketReceive
                                                },
                                                boundary: std::mem::take(&mut pending_boundary),
                                                gap: pending_gap.take(),
                                            },
                                            &frame.iq_samples,
                                        ) {
                                            workers.wake();
                                        }
                                    } else {
                                        record_excluded(
                                            &publisher,
                                            frame.iq_samples.len() / 2,
                                            receiving,
                                        );
                                    }
                                }
                                Err(()) => {
                                    publisher
                                        .history
                                        .counters
                                        .p2_old_packets
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            model.lock_unpoisoned().apply_ddc_frame(frame);
                        }
                        Some(P2Event::HighPriorityFromSdr(packet)) => {
                            frontend.observe_hardware_ptt(packet.ptt_bits & 1 != 0, Instant::now());
                            if transmitting
                                && (packet.adc_overflows & 1 != 0
                                    || crate::saturn_adc_to_watts(
                                        packet.forward_power,
                                        32,
                                        config.tx_power_meter_scale,
                                    ) > crate::remote_tx_power_trip_watts())
                            {
                                runtime.ingress.stop(Fault::SevereOverdrive);
                            }
                            model.lock_unpoisoned().apply_high_priority(packet);
                        }
                        _ => {}
                    }
                }
                Acquisition::Direct(rx) => {
                    let now = Instant::now();
                    if frontend.hardware_ptt_poll_due(now) {
                        match rx.read_ptt_input() {
                            Ok(pressed) => frontend.observe_hardware_ptt(pressed, now),
                            Err(error) => frontend.hardware_ptt_read_failed(now, &error),
                        }
                    }
                    // Apply RX controls after completed stop/native cleanup,
                    // even when a TX fault remains latched. Startup/TX readiness
                    // deliberately rejects that fault and cannot gate the RX NCO.
                    // Existing feedback preparation keeps its acquisition route.
                    if runtime.ingress.receive_control_ready() || runtime.link.preparing() {
                        if direct_applied.0 != requested.0 {
                            rx.tune(requested.0)?;
                        }
                        if direct_applied.1 != requested.1 {
                            rx.set_rx_antenna(requested.1)?;
                        }
                        if direct_applied.2 != requested.2 {
                            rx.set_rx_attenuation(requested.2)?;
                        }
                        direct_applied = requested;
                        if new_epoch && receiving {
                            applied_after = (epoch != 1).then(Instant::now);
                            new_epoch = false;
                        }
                    }
                    let outcome = rx.read_iq(&mut iq)?;
                    requires_drain = outcome.requires_drain;
                    if outcome.source.is_some_and(|source| source.discontinuity) {
                        let gap = Gap::DmaDiscontinuity;
                        record_source_gap(&publisher, gap);
                        pending_gap = Some(gap);
                    }
                    if outcome.samples_ready {
                        first_iq_us.get_or_insert_with(startup_us);
                        received_frames = received_frames.saturating_add(1);
                        received_pairs = received_pairs.saturating_add((iq.len() / 2) as u64);
                        let source = outcome
                            .source
                            .expect("parsed XDMA IQ has a DMA observation");
                        if receiving
                            && !new_epoch
                            && applied_after.is_none_or(|boundary| source.read_started > boundary)
                        {
                            if publisher.push(
                                Input {
                                    stream,
                                    source: Source::Dma {
                                        first_read: source.first_sequence,
                                        last_read: source.sequence,
                                    },
                                    observed: source.completed_at,
                                    clock: ClockStage::DmaReadComplete,
                                    boundary: std::mem::take(&mut pending_boundary),
                                    gap: pending_gap.take(),
                                },
                                &iq,
                            ) {
                                workers.wake();
                            }
                        } else {
                            record_excluded(&publisher, iq.len() / 2, receiving);
                        }
                    }
                    if last_health.elapsed() >= Duration::from_secs(1) {
                        // Existing owner's configured poll/arm policy is intact.
                        let _ = rx.sample_per_ddc_almost_full_telemetry();
                        rx.sample_rx_counter_v31();
                        let _ = rx.sample_extended_telemetry();
                        last_health = Instant::now();
                    }
                    if let Radio::Direct(radio) = &radio {
                        let power = radio.snapshot();
                        if power.keyed && power.forward_watts > crate::remote_tx_power_trip_watts()
                        {
                            runtime.ingress.stop(Fault::SevereOverdrive);
                        }
                    }
                }
            }
            Ok(())
        })();
        #[cfg(test)]
        trace_step("receive", receive_started);
        if let Err(error) = receive {
            workers.invalidate();
            if terminal_error.is_none() {
                terminal_error = Some(error);
            }
            runtime.request_stop();
            stopping = true;
        }
        if !requires_drain && publisher.flush_if_due() {
            workers.wake();
        }
        if let Some(report) = workers.report() {
            rx_performance = report.performance;
            if report.epoch == epoch && receiving {
                let meter = report.meter.map(|raw| {
                    crate::rx_thread::correct_smeter_dbm(
                        raw,
                        snapshot.desired.rx_attenuation_db,
                        config.smeter_calibration_db,
                    )
                });
                let mut current = model.lock_unpoisoned();
                current.observed.ddc0_meter_dbm = meter;
                current.observed.rx_wbfm_stereo_detected = report.stereo;
                current.observed.rx_nnr_model_slot = report.nnr_slot;
                snapshot.observed.ddc0_meter_dbm = meter;
                snapshot.observed.rx_wbfm_stereo_detected = report.stereo;
                snapshot.observed.rx_nnr_model_slot = report.nnr_slot;
            }
        }
        if last_state.elapsed() >= Duration::from_millis(200) {
            #[cfg(test)]
            let started = Instant::now();
            // Full settings are change notifications, not a meter heartbeat.
            // Repeating the entire configuration while idle starves small
            // browsers with hundreds of settings messages per second.
            if published_desired.as_ref() != Some(&snapshot.desired) {
                frontend.publish_radio_state_rx(&snapshot, Some(workers.media_stamp(epoch)));
                published_desired = Some(snapshot.desired.clone());
            } else {
                // Late clients still need the small observer capability
                // reports, without replaying every radio setting.
                frontend.publish_observer_capabilities();
                frontend.publish_telemetry_rx(&snapshot, Some(workers.media_stamp(epoch)));
            }
            #[cfg(test)]
            trace_step("publish-state", started);
            last_state = Instant::now();
        }
        if last_status.elapsed() >= Duration::from_secs(1) {
            #[cfg(test)]
            let started = Instant::now();
            let counter = match &acquisition {
                Acquisition::Direct(rx) => Some(rx.rx_counter_v31_json()),
                Acquisition::P2(_) => None,
            };
            let label = if backend == RadioBackend::Xdma {
                "xdma"
            } else {
                "p2"
            };
            let clients = frontend.client_snapshot();
            let ddc_per_second =
                (received_frames - status_rx_frames) as f64 / last_status.elapsed().as_secs_f64();
            let tx_performance = runtime.ingress.performance.lock_unpoisoned().clone();
            let acquisition_json = match &acquisition {
                Acquisition::Direct(rx) => Some(rx.acquisition_study_json()),
                Acquisition::P2(_) => None,
            };
            let continuity_json = workers.telemetry(&publisher.history);
            for path in [ready, perf] {
                let (phase, clean_idle) = runtime.ingress.host_readiness();
                let observation = crate::xdma_telemetry::SharedHostObservation {
                    model: &snapshot,
                    clients: &clients,
                    ddc_per_second,
                    identity: acquisition_identity.as_ref(),
                    performance: Some((&rx_performance, &tx_performance)),
                    continuity_json: Some(&continuity_json),
                    acquisition_json: acquisition_json.as_deref(),
                };
                if let Err(error) = crate::xdma_telemetry::record_shared_observed_host_status(
                    path,
                    label,
                    phase,
                    counter.clone(),
                    clean_idle && !stopping,
                    received_frames,
                    received_pairs,
                    Some(&observation),
                ) {
                    if terminal_error.is_none() {
                        terminal_error = Some(error.into());
                    }
                    runtime.request_stop();
                    stopping = true;
                }
            }
            if admitted && !logged_startup {
                if let Some(first_iq_us) = first_iq_us {
                    let ready_us = startup_us();
                    eprintln!(
                        "saturn-bridge: startup backend={label} io_prepared_us={io_prepared_us} \
                         continuity_ready_us={continuity_ready_us} rx_workers_ready_us={rx_workers_ready_us} \
                         native_owner_ready_us={native_owner_ready_us} acquisition_started_us={acquisition_started_us} \
                         first_iq_us={first_iq_us} ready_snapshot_us={ready_us}"
                    );
                    logged_startup = true;
                }
            }
            status_rx_frames = received_frames;
            last_status = Instant::now();
            #[cfg(test)]
            trace_step("write-status", started);
        }
        match runtime.done.try_recv() {
            Ok(result) => {
                if let Err(fault) = result {
                    if terminal_error.is_none() {
                        terminal_error = Some(fault_error(fault).into());
                    }
                }
                break;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                terminal_error =
                    Some(std::io::Error::other("shared owner exited without completion").into());
                break;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        // One DMA buffer per turn, then all control/stop/restoration services
        // above run again. Do not add an idle delay while completed buffers
        // remain: small DMA reads can arrive faster than 1 kHz. Sleeping after
        // every buffer accumulated old feedback despite an available reader.
        // This neither retimes samples nor changes freshness/polling limits.
        io.wait_for_input(acquisition_wait(requires_drain));
    }
    workers.invalidate();
    publisher.flush();
    if let Some(worker) = runtime.worker.take() {
        worker
            .join()
            .map_err(|_| std::io::Error::other("shared owner panicked"))?;
    }
    io.joined(&runtime);
    if let Acquisition::P2(p2) = &acquisition {
        p2.shared_stop_run(&model.lock_unpoisoned())?;
    }
    if let Some(error) = terminal_error {
        return Err(error);
    }
    Ok(())
}
fn clear_rx_observations(model: &mut RadioModel) {
    model.observed.ddc0_meter_dbm = None;
    model.observed.rx_nnr_model_slot = None;
    model.observed.rx_wbfm_stereo_detected = false;
}

fn record_excluded(publisher: &Publisher, pairs: usize, receiving: bool) {
    let counters = &publisher.history.counters;
    let counter = if receiving {
        &counters.transition_excluded
    } else {
        &counters.tx_excluded
    };
    counter.fetch_add(pairs as u64, Ordering::Relaxed);
}

fn record_source_gap(publisher: &Publisher, gap: Gap) {
    let counters = &publisher.history.counters;
    counters
        .source_discontinuities
        .fetch_add(1, Ordering::Relaxed);
    if let Gap::P2MissingPackets(count) = gap {
        counters
            .p2_missing_packets
            .fetch_add(u64::from(count), Ordering::Relaxed);
    }
}

fn receive_control(
    command: TciCommand,
    front: &TciFrontend,
    model: &Arc<Mutex<RadioModel>>,
    ingress: &crate::tx_thread::ps_ingress::SharedIngress,
    audio_controls: &mut AudioControls,
) {
    use TciCommand::*;
    let mut m = model.lock_unpoisoned();
    match command {
        SatpControl { client_id, action } if matches!(action.as_str(), "pair" | "renew") => {
            crate::satp_control::handle_pairing(&action, client_id, &mut m, front);
        }
        RequestRadioState { client_id } => front.publish_standard_radio_state_to(client_id, &m),
        SaturnPing {
            client_id,
            nonce,
            sent_at,
        } => front.publish_saturn_pong(client_id, &nonce, &sent_at),
        SetIqStreaming
        | RequestSmeter
        | ClientConnected
        | SplitSessionOpen { .. }
        | SplitSessionLane { .. } => {}
        SetAudioStreaming(enabled) => {
            audio_controls.reset = audio_controls.reset.wrapping_add(1);
            if enabled {
                front.publish_audio_started(48000);
            } else {
                front.publish_audio_stopped();
            }
        }
        SetAudioSampleRate(_) | SetAudioChannels(_) => {
            audio_controls.reset = audio_controls.reset.wrapping_add(1);
            front.publish_audio_started(48000);
        }
        SetAudioFrameSamples(samples) => {
            audio_controls.frame_samples = Some(samples as usize);
        }
        SetRxVolume(value) => m.desired.rx_volume_db = value.clamp(-40., 12.),
        SetTxMonitor(enabled) => {
            m.desired.tx_monitor_enabled = enabled && m.desired.tx_monitor_available;
            front.publish_radio_state(&m);
        }
        SetRxHeadphones(enabled) => {
            m.desired.rx_headphones_enabled = enabled && m.desired.rx_headphones_available;
            front.publish_radio_state(&m);
        }
        SetTxMonitorLevel(level) => {
            m.desired.tx_monitor_level_db = crate::tx_monitor::clamp_level(level);
            front.publish_radio_state(&m);
        }
        SetFilterBand { low_hz, high_hz } => {
            m.desired.filter_low_hz = low_hz;
            m.desired.filter_high_hz = high_hz;
        }
        SetRxSsqlEnabled(value) => m.desired.rx_ssql_enabled = value,
        SetRxSsqlThreshold(value) => m.desired.rx_ssql_threshold = value.clamp(0., 100.),
        SetRxNoiseReductionMode(value) => m.desired.rx_noise_reduction_mode = value,
        SetRxNoiseReductionEnabled(enabled) => {
            m.desired.rx_noise_reduction_mode = if enabled {
                crate::radio_model::NoiseReductionMode::Nr1
            } else {
                crate::radio_model::NoiseReductionMode::Off
            }
        }
        SetRxNoiseReductionLevel(value) => {
            m.desired.rx_noise_reduction_level = value.clamp(0., 100.)
        }
        SetRxNr2GainMethod(value) => m.desired.rx_nr2_gain_method = value,
        SetRxNr2NpeMethod(value) => m.desired.rx_nr2_npe_method = value,
        SetRxNr2PostFilterEnabled(value) => m.desired.rx_nr2_post_filter_enabled = value,
        SetRxWbfmDeemphasis(value) => m.desired.rx_wbfm_deemphasis = value,
        SetAgcMode(value) => m.desired.agc_mode = value,
        SetAgcGain(value) => m.desired.agc_gain = value.clamp(0., 100.),
        SetNoiseBlankerMode(value) => m.desired.nb_mode = value,
        SetNoiseBlankerThreshold(value) => m.desired.nb_threshold = value.clamp(0., 100.),
        SetAnfEnabled(value) => m.desired.anf_enabled = value,
        SetRxEqEnabled(value) => m.desired.rx_eq_enabled = value,
        SetRxEqBand { band, gain_db } if band < m.desired.rx_eq_bands.len() => {
            m.desired.rx_eq_bands[band] = gain_db.clamp(-20, 20)
        }
        SetRxFftSize(size) => {
            let value = size.clamp(1024, 262144);
            m.desired.rx_fft_size = 1 << (31 - value.leading_zeros());
        }
        SetRxLowLatency(value) => m.desired.rx_low_latency = value,
        SetIqSampleRate(value) if value == m.desired.ddc0_sample_rate_khz as u32 * 1000 => {}
        SetIqCenter(value) if value == m.desired.iq_center_hz => {}
        SetRxAdc(value) if value == m.desired.ddc0_adc => {}
        SetRxAntenna(value) if value == m.desired.rx_antenna => {}
        SetRxAttenuation(value) if value == m.desired.rx_attenuation_db => {}
        SetRxAntenna(_) | SetRxAttenuation(_) | SetRxAdc(_) | SetIqCenter(_)
        | SetIqSampleRate(_) => {
            // No untagged route mutation while a correction generation exists.
            ingress.stop(Fault::WrongRoute);
            front.publish_shared_control_unavailable("fixed-feedback-geometry");
        }
        _ => {
            front.publish_shared_control_unavailable("unsupported-control");
            front.publish_radio_state(&m);
        }
    }
}
