use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::BridgeConfig;
use crate::display_spectrum::SpectrumRow;
use crate::radio_model::{NoiseReductionMode, RadioModel};
use crate::sync_ext::MutexExt;
use crate::tx_codec::TxCodecRuntimeFlags;

mod client;
mod command_queue;
mod hardware_ptt;
mod outbound;
mod protocol;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_authorization;
#[cfg(all(
    test,
    feature = "offline-puresignal-owner-native",
    not(saturn_bridge_stub_native)
))]
pub(crate) mod ps_ingress_fixture;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) use crate::tx_thread::ps_media;
mod rx_capture;
mod rx_codec;
mod rx_pcm;
mod session_pair;

#[cfg(test)]
mod display_replay;
#[cfg(test)]
mod tests;

pub(crate) use client::*;
pub(crate) use command_queue::*;
pub(crate) use hardware_ptt::*;
pub(crate) use outbound::*;
pub(crate) use protocol::*;
pub(crate) use rx_codec::*;
pub(crate) use session_pair::*;

pub struct TciFrontend {
    accept_ready: Arc<AtomicBool>,
    accept_stop: Arc<AtomicBool>,
    clients: ClientRegistry,
    operator_client_id: Arc<AtomicU64>,
    operator_control_at: Arc<Mutex<Option<Instant>>>,
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    #[allow(dead_code)] // held for explicit pre-client review installation
    shared_tx: Arc<Mutex<Option<crate::tx_thread::ps_ingress::SharedIngress>>>,
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    digital_ingress: std::sync::OnceLock<crate::tx_thread::ps_ingress::SharedIngress>,
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    digital_rx_context: AtomicU64,
    drop_count: Arc<AtomicU64>,
    command_queue: TciCommandMailboxReceiver,
    hardware_commands: TciCommandMailboxSender,
    hardware_ptt: Mutex<HardwarePttRouting>,
    active_connections: Arc<AtomicU64>,
    rejected_connections: Arc<AtomicU64>,
    connection_high_watermark: Arc<AtomicU64>,
    full_rate_iq_stats: Arc<FullRateIqTransportStats>,
    display: DisplayTransport,
    display_rate_limited_count: AtomicU64,
    // TX media priority is derived from the bridge's authoritative
    // TX intent/armed/keyed state, not from a browser command. While active,
    // RX binary frames are suppressed on the media lane so uplink mic owns the
    // media TCP send buffer. Cleared automatically when TX returns to RX,
    // eliminating the stuck-flag class of bug. Single source of truth.
    tx_media_priority_active: AtomicBool,
    rf_monitor_available: AtomicBool,
    correction_monitor_available: AtomicBool,
    tx_power_meter_scale: f32,
    remote_tx_rf_enabled: bool,
    display_frame_interval: Duration,
    last_display_frame_at: Mutex<Option<Instant>>,
    // Independent of RX's display clock: suppressed RX publications must not
    // consume TX slots. At most 10 display frames/s, each <= 32 KiB of IQ.
    last_tx_display_frame_at: Mutex<Option<Instant>>,
    rx_pcm_frame: AtomicU64,
    rx_audio_transport_rate_hz: u32,
    rx_audio_transport_channels: u32,
    _accept_thread: JoinGuard,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TciClientSnapshot {
    pub active: bool,
    pub iq_stream_enabled: bool,
    pub audio_stream_enabled: bool,
    pub outbound_drops: u64,
    pub active_connections: u64,
    pub connection_limit: u64,
    pub rejected_connections: u64,
    pub connection_high_watermark: u64,
    pub safety_enqueue_to_write_p50_us: u64,
    pub safety_enqueue_to_write_p95_us: u64,
    pub safety_enqueue_to_write_p99_us: u64,
    pub control_enqueue_to_write_p50_us: u64,
    pub control_enqueue_to_write_p95_us: u64,
    pub control_enqueue_to_write_p99_us: u64,
    pub display_replaced_per_sec: u64,
    pub display_dropped_per_sec: u64,
    pub control_replaced_per_sec: u64,
    pub control_dropped_per_sec: u64,
    pub audio_dropped_per_sec: u64,
    pub audio_seq_gap_count: u64,
    pub audio_panic_drain_count: u64,
    pub rx_opus_overflow_samples_total: u64,
    pub rx_opus_contention_drops_total: u64,
    pub send_blocked_ms: u64,
    pub outbound_high_watermark_bytes: u64,
    pub outbound_queued_bytes: u64,
    pub tcp_outq_high_watermark_bytes: u64,
    pub display_rate_limited_per_sec: u64,
    pub full_rate_iq_enqueued_deliveries_total: u64,
    pub full_rate_iq_written_deliveries_total: u64,
    pub full_rate_iq_dropped_deliveries_total: u64,
    pub full_rate_iq_dropped_deliveries_per_sec: u64,
    pub full_rate_iq_drops_by_reason: [u64; 6],
    pub full_rate_iq_last_drop_epoch_ms: u64,
    pub full_rate_iq_in_flight: u64,
    pub transport_stall_max_us: [u64; 4],
    pub full_rate_iq_queue_depth: u64,
    pub full_rate_iq_queue_high_watermark: u64,
    pub full_rate_iq_queue_capacity_per_client: u64,
    pub safety_queue_depth_overflow_count: u64,
    pub control_queue_high_watermark: u64,
    pub command_queue_depth: u64,
    pub command_queue_high_watermark: u64,
    pub command_control_coalesced: u64,
    pub command_control_dropped: u64,
    pub command_mic_dropped: u64,
    /// Queued arm requests and microphone frames removed because a release or
    /// disconnect arrived after them, and numeric controls refused as NaN or
    /// infinite. All three are totals since the Bridge started.
    pub command_arm_cancelled: u64,
    pub command_mic_cancelled: u64,
    pub non_finite_controls_rejected: u64,
    /// TCP_NODELAY on accepted TCI sockets: the setting, and how many sockets the kernel read back as on or the Bridge
    /// could not set or read back (totals since the Bridge started).
    pub nodelay_enabled: bool,
    pub nodelay_confirmed_total: u64,
    pub nodelay_failed_total: u64,
    pub split_control_clients: u64,
    pub split_media_clients: u64,
    pub split_paired_sessions: u64,
    pub tx_uplink_degraded: bool,
    pub tx_mic_browser_dropped_count: u64,
    pub tx_uplink_buffered_bytes: u64,
    pub tx_uplink_buffered_high_watermark_bytes: u64,
    pub tx_mic_last_arrived_seq: u32,
    pub tx_mic_seq_gap_count: u64,
    pub tx_mic_age_ms: u64,
    pub tx_media_priority_active: bool,
    pub tx_codec_decode_error_count: u64,
    pub tx_codec_stale_drop_count: u64,
    pub tx_codec_release_flush_count: u64,
    pub(crate) display_spectrum_clients: u64,
    pub(crate) spectrum: SpectrumTransportSnapshot,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TciMediaDemand {
    /// Keep passband metering alive for control-only clients.
    pub(crate) client_active: bool,
    /// Some client wants RX IQ in any form, so the backend must decode it.
    pub(crate) iq_stream_enabled: bool,
    pub(crate) audio_stream_enabled: bool,
    /// Some media/legacy client still receives the full-rate raw IQ stream.
    pub(crate) raw_iq_stream_enabled: bool,
    /// Some media/legacy client receives server-computed spectrum rows.
    pub(crate) spectrum_stream_enabled: bool,
}

struct JoinGuard {
    #[allow(dead_code)]
    handle: thread::JoinHandle<()>,
}

/// Four authenticated split clients use at most two bridge sockets each.
pub(crate) const MAX_TCI_CONNECTIONS: u64 = 8;

fn listener_addrs(configured: SocketAddr) -> Vec<SocketAddr> {
    let mut addrs = vec![configured];
    if !configured.ip().is_loopback() && !configured.ip().is_unspecified() {
        let loopback_ip = match configured.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        addrs.push(SocketAddr::new(loopback_ip, configured.port()));
    }
    addrs
}

fn try_reserve_connection_slot(active: &AtomicU64, high_watermark: &AtomicU64) -> bool {
    loop {
        let current = active.load(Ordering::Acquire);
        if current >= MAX_TCI_CONNECTIONS {
            return false;
        }
        if active
            .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            high_watermark.fetch_max(current + 1, Ordering::Relaxed);
            return true;
        }
    }
}

fn display_frame_due_at(last: &mut Option<Instant>, interval: Duration, now: Instant) -> bool {
    if last.is_some_and(|at| now.saturating_duration_since(at) < interval) {
        return false;
    }
    *last = Some(now);
    true
}

impl TciFrontend {
    /// Returns the frontend plus the command stream fed by client threads.
    /// The receiver stays outside the frontend so the frontend itself is
    /// `Sync` and can be shared with the RX thread behind an `Arc`.
    pub fn bind(
        config: &BridgeConfig,
        radio_model: Arc<Mutex<RadioModel>>,
    ) -> io::Result<(Self, TciCommandMailboxReceiver)> {
        Self::bind_with_display_spectrum(config, radio_model, false)
    }

    /// Direct-XDMA passes `true` so the capability is known before the first
    /// client can connect; P2 keeps raw IQ only.
    pub fn bind_with_display_spectrum(
        config: &BridgeConfig,
        radio_model: Arc<Mutex<RadioModel>>,
        display_spectrum_supported: bool,
    ) -> io::Result<(Self, TciCommandMailboxReceiver)> {
        Self::bind_inner(config, radio_model, display_spectrum_supported, true)
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn reserve_shared_startup(
        config: &BridgeConfig,
        model: Arc<Mutex<RadioModel>>,
        spectrum: bool,
    ) -> io::Result<(Self, TciCommandMailboxReceiver)> {
        Self::bind_inner(config, model, spectrum, false)
    }
    fn bind_inner(
        config: &BridgeConfig,
        radio_model: Arc<Mutex<RadioModel>>,
        display_spectrum_supported: bool,
        accept_clients: bool,
    ) -> io::Result<(Self, TciCommandMailboxReceiver)> {
        {
            let mut model = radio_model.lock_unpoisoned();
            model.satp.enabled = config.satp_enabled;
            model.satp.source = config.tx_audio_source;
            model.satp.loss_timeout = config.satp_audio_loss_timeout;
        }
        let listeners = listener_addrs(config.tci_bind_addr)
            .into_iter()
            .map(|addr| {
                let listener = TcpListener::bind(addr)?;
                listener.set_nonblocking(true)?;
                println!("saturn-bridge: TCI websocket listening on {addr}");
                Ok(listener)
            })
            .collect::<io::Result<Vec<_>>>()?;
        // Decide and log the TCP_NODELAY setting now, not at the first client.
        client::tci_nodelay_enabled();

        let (command_tx, command_rx) = tci_command_mailbox();
        let clients = Arc::new(Mutex::new(BTreeMap::new()));
        let next_client_id = Arc::new(AtomicU64::new(0));
        let operator_client_id = Arc::new(AtomicU64::new(0));
        let operator_control_at = Arc::new(Mutex::new(None));
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        let shared_tx = Arc::new(Mutex::new(None));
        let drop_count = Arc::new(AtomicU64::new(0));
        let active_connections = Arc::new(AtomicU64::new(0));
        let rejected_connections = Arc::new(AtomicU64::new(0));
        let connection_high_watermark = Arc::new(AtomicU64::new(0));
        let full_rate_iq_stats = Arc::new(FullRateIqTransportStats::default());
        let display = DisplayTransport {
            spectrum_supported: display_spectrum_supported,
            spectrum_stats: Arc::new(SpectrumTransportStats::default()),
        };
        let client_display = display.clone();
        let remote_tx_rf_enabled = config.remote_tx_rf_enabled;
        let satp_advertisement = (config.satp_enabled, config.satp_bind_addr.port());
        let tx_codec_runtime_flags = TxCodecRuntimeFlags {
            opus_decode_enabled: config.tx_opus_decode_enabled,
        };

        let hardware_commands = command_tx.clone();
        let client_registry = clients.clone();
        let accept_ready = Arc::new(AtomicBool::new(accept_clients));
        let accept_gate = accept_ready.clone();
        let accept_stop = Arc::new(AtomicBool::new(false));
        let accept_ended = accept_stop.clone();
        let next_client = next_client_id.clone();
        let operator_client = operator_client_id.clone();
        let operator_control = operator_control_at.clone();
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        let shared_tx_accept = shared_tx.clone();
        let drop_counter = drop_count.clone();
        let active_connection_counter = active_connections.clone();
        let rejected_connection_counter = rejected_connections.clone();
        let connection_high_water = connection_high_watermark.clone();
        let full_rate_iq_transport_stats = Arc::clone(&full_rate_iq_stats);
        let radio_model = radio_model.clone();
        let handle = thread::spawn(move || loop {
            if accept_ended.load(Ordering::Acquire) {
                break;
            }
            if !accept_gate.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            let mut accepted_connection = false;
            for listener in &listeners {
                match listener.accept() {
                    Ok((stream, addr)) => {
                        accepted_connection = true;
                        if !try_reserve_connection_slot(
                            &active_connection_counter,
                            &connection_high_water,
                        ) {
                            rejected_connection_counter.fetch_add(1, Ordering::Relaxed);
                            eprintln!(
                            "saturn-bridge: rejecting TCI websocket from {addr}: connection limit {} reached",
                            MAX_TCI_CONNECTIONS
                        );
                            drop(stream);
                            continue;
                        }
                        let client_id = next_client.fetch_add(1, Ordering::SeqCst) + 1;
                        println!(
                            "saturn-bridge: TCI websocket client {client_id} connected from {addr}"
                        );

                        let command_tx = command_tx.clone();
                        let clients = client_registry.clone();
                        let operator_client_id = operator_client.clone();
                        let operator_control_at = operator_control.clone();
                        #[cfg(feature = "offline-puresignal-owner-adapters")]
                        let shared_tx = shared_tx_accept.clone();
                        let drop_count = drop_counter.clone();
                        let radio_model = radio_model.clone();
                        let tx_codec_runtime_flags = tx_codec_runtime_flags;
                        let satp_advertisement = satp_advertisement;
                        let active_connections = active_connection_counter.clone();
                        let full_rate_iq_stats = Arc::clone(&full_rate_iq_transport_stats);
                        let display = client_display.clone();

                        thread::spawn(move || {
                            handle_client(
                                stream,
                                addr,
                                client_id,
                                &command_tx,
                                &clients,
                                &operator_client_id,
                                &operator_control_at,
                                &radio_model,
                                &drop_count,
                                &full_rate_iq_stats,
                                remote_tx_rf_enabled,
                                tx_codec_runtime_flags,
                                satp_advertisement,
                                &display,
                                #[cfg(feature = "offline-puresignal-owner-adapters")]
                                &shared_tx,
                            );
                            active_connections.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        eprintln!("saturn-bridge: TCI listener error: {error}");
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            }
            if !accepted_connection {
                thread::sleep(Duration::from_millis(50));
            }
        });

        let frontend = Self {
            accept_ready,
            accept_stop,
            clients,
            operator_client_id,
            operator_control_at,
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            shared_tx,
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            digital_ingress: std::sync::OnceLock::new(),
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            digital_rx_context: AtomicU64::new(0),
            drop_count,
            command_queue: command_rx.clone(),
            hardware_commands,
            hardware_ptt: Mutex::new(HardwarePttRouting::default()),
            active_connections,
            rejected_connections,
            connection_high_watermark,
            full_rate_iq_stats,
            display,
            display_rate_limited_count: AtomicU64::new(0),
            tx_media_priority_active: AtomicBool::new(false),
            rf_monitor_available: AtomicBool::new(false),
            correction_monitor_available: AtomicBool::new(false),
            tx_power_meter_scale: config.tx_power_meter_scale,
            remote_tx_rf_enabled,
            display_frame_interval: display_frame_interval_for_limit(config.display_frame_limit_hz),
            last_display_frame_at: Mutex::new(None),
            last_tx_display_frame_at: Mutex::new(None),
            rx_pcm_frame: AtomicU64::new(0),
            rx_audio_transport_rate_hz: config.rx_audio_transport_rate_hz,
            rx_audio_transport_channels: config.rx_audio_transport_channels.clamp(1, 2),
            _accept_thread: JoinGuard { handle },
        };
        Ok((frontend, command_rx))
    }
    /// One-time installation before clients. Only explicit shared startup or
    /// offline fixtures call this; the installed default remains Legacy.
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    #[allow(dead_code)] // not activated by installed startup
    pub(crate) fn install_shared_tx(
        &self,
        ingress: crate::tx_thread::ps_ingress::SharedIngress,
    ) -> io::Result<()> {
        if self.accept_ready.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "shared owner requires reserved startup before accepting clients",
            ));
        }
        let clients = self
            .clients
            .try_lock()
            .map_err(|_| io::Error::other("TCI registry busy"))?;
        if !clients.is_empty() {
            return Err(io::Error::other("TX owner must be selected before clients"));
        }
        let mut slot = self.shared_tx.lock_unpoisoned();
        if slot.is_some() {
            return Err(io::Error::other("TX owner already selected"));
        }
        self.digital_ingress
            .set(ingress.clone())
            .map_err(|_| io::Error::other("Digital ingress already installed"))?;
        *slot = Some(ingress);
        Ok(())
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn admit_shared_clients(&self) -> io::Result<()> {
        let slot = self.shared_tx.lock_unpoisoned();
        if slot.as_ref().is_none_or(|s| !s.startup_ready()) {
            return Err(io::Error::other("shared owner is not configured and clean"));
        }
        self.accept_ready.store(true, Ordering::Release);
        Ok(())
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn shared_operator_ingress(&self) -> ps_authorization::OperatorIngress {
        ps_authorization::OperatorIngress::from_registry(
            self.clients.clone(),
            self.operator_client_id.clone(),
        )
    }

    /// Set the bridge's authoritative TX media-priority state.
    /// Called from the main loop from TX intent/armed/keyed state. While true,
    /// RX IQ/audio are suppressed; independently bounded TX baseband display
    /// remains on the media lane. The flag
    /// cannot drift out of sync because there is no browser-owned state to
    /// forget to clear.
    pub fn set_tx_media_priority_active(&self, active: bool) {
        let previous = self
            .tx_media_priority_active
            .swap(active, Ordering::Relaxed);
        if previous != active {
            self.break_pcm_continuity();
            self.reset_digital_rx_audio();
        }
        set_rx_opus_tx_priority(active);
    }

    pub fn tx_media_priority_active(&self) -> bool {
        self.tx_media_priority_active.load(Ordering::Relaxed)
    }

    pub fn has_split_paired_session(&self) -> bool {
        let clients = self.clients.lock_unpoisoned();
        split_paired_session_count(&clients) > 0
    }

    pub fn last_operator_control_at(&self) -> Option<Instant> {
        *self.operator_control_at.lock_unpoisoned()
    }

    pub fn clear_split_release_window(&self) {
        let operator_client_id = self.operator_client_id.load(Ordering::SeqCst);
        set_split_media_ignore_until(&self.clients, operator_client_id, None);
    }

    pub fn mark_split_released(&self, now: Instant) {
        let operator_client_id = self.operator_client_id.load(Ordering::SeqCst);
        flush_client_tx_codec_decode_queue(&self.clients, operator_client_id);
        set_split_media_ignore_until(
            &self.clients,
            operator_client_id,
            Some(now + SPLIT_RELEASE_IGNORE_WINDOW),
        );
        // Source-of-truth release: bridge clears media priority here so the
        // next send_message call lifts RX media suppression on the media lane.
        // Replaces the previous per-client clear_tx_media_priority_active; the
        // stuck-flag class of bug cannot recur because there is no per-client
        // flag to drift out of sync.
        self.set_tx_media_priority_active(false);
    }

    #[cfg(test)]
    pub(crate) fn writer_trial_stats(&self) -> Arc<FullRateIqTransportStats> {
        self.full_rate_iq_stats.clone()
    }

    pub fn client_snapshot(&self) -> TciClientSnapshot {
        let clients = self.clients.lock_unpoisoned();
        let full_rate_iq = self.full_rate_iq_stats.snapshot_and_drain_interval();
        let now = Instant::now();
        let mut safety_latencies_us = Vec::new();
        let mut control_latencies_us = Vec::new();
        let mut display_replaced_per_sec = 0u64;
        let mut display_dropped_per_sec = 0u64;
        let mut control_replaced_per_sec = 0u64;
        let mut control_dropped_per_sec = 0u64;
        let mut audio_dropped_per_sec = 0u64;
        let mut audio_panic_drain_count = 0u64;
        let mut send_blocked_ms = 0u64;
        let mut outbound_high_watermark_bytes = 0u64;
        let mut outbound_queued_bytes = 0u64;
        let mut tcp_outq_high_watermark_bytes = 0u64;
        let mut safety_queue_depth_overflow_count = 0u64;
        let mut control_queue_high_watermark = 0u64;

        for client in clients.values() {
            let delta = client.outbound.drain_stats();
            safety_latencies_us.extend(delta.safety_latencies_us);
            control_latencies_us.extend(delta.control_latencies_us);
            display_replaced_per_sec =
                display_replaced_per_sec.saturating_add(delta.display_replaced);
            display_dropped_per_sec = display_dropped_per_sec.saturating_add(delta.display_dropped);
            control_replaced_per_sec =
                control_replaced_per_sec.saturating_add(delta.control_replaced);
            control_dropped_per_sec = control_dropped_per_sec.saturating_add(delta.control_dropped);
            audio_dropped_per_sec = audio_dropped_per_sec.saturating_add(delta.audio_dropped);
            audio_panic_drain_count =
                audio_panic_drain_count.saturating_add(delta.audio_panic_drain);
            send_blocked_ms = send_blocked_ms.saturating_add(delta.send_blocked_ms);
            outbound_high_watermark_bytes =
                outbound_high_watermark_bytes.max(delta.outbound_high_watermark_bytes);
            outbound_queued_bytes = outbound_queued_bytes.max(client.outbound.queued_bytes());
            tcp_outq_high_watermark_bytes =
                tcp_outq_high_watermark_bytes.max(delta.tcp_outq_high_watermark_bytes);
            safety_queue_depth_overflow_count =
                safety_queue_depth_overflow_count.saturating_add(delta.safety_queue_depth_overflow);
            control_queue_high_watermark =
                control_queue_high_watermark.max(delta.control_queue_high_watermark);
        }

        let command_queue = self.command_queue.snapshot();
        let (rx_opus_overflow_samples_total, rx_opus_contention_drops_total) =
            RxOpusTransport::current()
                .map(RxOpusTransport::drop_counts)
                .unwrap_or_default();

        TciClientSnapshot {
            active: !clients.is_empty(),
            iq_stream_enabled: clients
                .values()
                .any(|client| client.state.iq_stream_enabled),
            audio_stream_enabled: clients
                .values()
                .any(|client| client.state.audio_stream_enabled),
            outbound_drops: self.drop_count.load(Ordering::Relaxed),
            active_connections: self.active_connections.load(Ordering::Relaxed),
            connection_limit: MAX_TCI_CONNECTIONS,
            rejected_connections: self.rejected_connections.load(Ordering::Relaxed),
            connection_high_watermark: self.connection_high_watermark.load(Ordering::Relaxed),
            safety_enqueue_to_write_p50_us: percentile_us(&mut safety_latencies_us, 50),
            safety_enqueue_to_write_p95_us: percentile_us(&mut safety_latencies_us, 95),
            safety_enqueue_to_write_p99_us: percentile_us(&mut safety_latencies_us, 99),
            control_enqueue_to_write_p50_us: percentile_us(&mut control_latencies_us, 50),
            control_enqueue_to_write_p95_us: percentile_us(&mut control_latencies_us, 95),
            control_enqueue_to_write_p99_us: percentile_us(&mut control_latencies_us, 99),
            display_replaced_per_sec,
            display_dropped_per_sec,
            control_replaced_per_sec,
            control_dropped_per_sec,
            audio_dropped_per_sec,
            audio_seq_gap_count: clients
                .values()
                .map(|client| client.state.audio_seq_gap_count)
                .sum(),
            audio_panic_drain_count,
            rx_opus_overflow_samples_total,
            rx_opus_contention_drops_total,
            send_blocked_ms,
            outbound_high_watermark_bytes,
            outbound_queued_bytes,
            tcp_outq_high_watermark_bytes,
            display_rate_limited_per_sec: self
                .display_rate_limited_count
                .swap(0, Ordering::Relaxed),
            full_rate_iq_enqueued_deliveries_total: full_rate_iq.enqueued_deliveries_total,
            full_rate_iq_written_deliveries_total: full_rate_iq.written_deliveries_total,
            full_rate_iq_dropped_deliveries_total: full_rate_iq.dropped_deliveries_total,
            full_rate_iq_dropped_deliveries_per_sec: full_rate_iq.dropped_deliveries_interval,
            full_rate_iq_drops_by_reason: full_rate_iq.drops_by_reason,
            full_rate_iq_last_drop_epoch_ms: full_rate_iq.last_drop_epoch_ms,
            full_rate_iq_in_flight: full_rate_iq.in_flight,
            transport_stall_max_us: full_rate_iq.stall_max_us,
            full_rate_iq_queue_depth: clients
                .values()
                .map(|client| client.outbound.full_rate_iq_queue_depth())
                .sum(),
            full_rate_iq_queue_high_watermark: full_rate_iq.queue_high_watermark,
            full_rate_iq_queue_capacity_per_client: MAX_FULL_RATE_IQ_QUEUE_MESSAGES as u64,
            safety_queue_depth_overflow_count,
            control_queue_high_watermark,
            command_queue_depth: command_queue.total_depth as u64,
            command_queue_high_watermark: command_queue.high_watermark as u64,
            command_control_coalesced: command_queue.control_coalesced,
            command_control_dropped: command_queue.control_dropped,
            command_mic_dropped: command_queue.mic_dropped,
            command_arm_cancelled: command_queue.arm_cancelled,
            command_mic_cancelled: command_queue.mic_cancelled,
            non_finite_controls_rejected: non_finite_controls_rejected_total(),
            nodelay_enabled: tci_nodelay_enabled(),
            nodelay_confirmed_total: NODELAY_STATS.confirmed(),
            nodelay_failed_total: NODELAY_STATS.failed(),
            split_control_clients: split_lane_client_count(&clients, SplitSocketKind::Control),
            split_media_clients: split_lane_client_count(&clients, SplitSocketKind::Media),
            split_paired_sessions: split_paired_session_count(&clients),
            tx_uplink_degraded: clients
                .values()
                .any(|client| client.state.tx_uplink_degraded),
            tx_mic_browser_dropped_count: clients
                .values()
                .map(|client| client.state.tx_mic_browser_dropped_count)
                .sum(),
            tx_uplink_buffered_bytes: clients
                .values()
                .map(|client| client.state.tx_uplink_buffered_bytes)
                .max()
                .unwrap_or(0),
            tx_uplink_buffered_high_watermark_bytes: clients
                .values()
                .map(|client| client.state.tx_uplink_buffered_high_watermark_bytes)
                .max()
                .unwrap_or(0),
            tx_mic_last_arrived_seq: clients
                .values()
                .map(|client| client.state.tx_mic_last_arrived_seq)
                .max()
                .unwrap_or(0),
            tx_mic_seq_gap_count: clients
                .values()
                .map(|client| client.state.tx_mic_seq_gap_count)
                .sum(),
            tx_mic_age_ms: clients
                .values()
                .filter_map(|client| client.state.tx_mic_last_arrived_at)
                .map(|arrived_at| now.saturating_duration_since(arrived_at).as_millis() as u64)
                .max()
                .unwrap_or(0),
            tx_media_priority_active: self.tx_media_priority_active(),
            tx_codec_decode_error_count: clients
                .values()
                .map(|client| client.state.tx_codec_decode_error_count)
                .sum(),
            tx_codec_stale_drop_count: clients
                .values()
                .map(|client| client.state.tx_codec_stale_drop_count)
                .sum(),
            tx_codec_release_flush_count: clients
                .values()
                .map(|client| client.state.tx_codec_release_flush_count)
                .sum(),
            display_spectrum_clients: clients
                .values()
                .filter(|client| client_receives_display_spectrum(client))
                .count() as u64,
            spectrum: self.display.spectrum_stats.snapshot(),
        }
    }

    /// Return the media demand without draining the one-second queue metrics.
    /// Direct-XDMA uses this cheap snapshot to avoid running DSP for media that
    /// no connected client requested.
    pub(crate) fn media_demand(&self) -> TciMediaDemand {
        let clients = self.clients.lock_unpoisoned();
        TciMediaDemand {
            client_active: !clients.is_empty(),
            iq_stream_enabled: clients
                .values()
                .any(|client| client.state.iq_stream_enabled),
            audio_stream_enabled: clients
                .values()
                .any(|client| client.state.audio_stream_enabled),
            raw_iq_stream_enabled: clients.values().any(client_receives_raw_iq),
            spectrum_stream_enabled: clients.values().any(client_receives_display_spectrum),
        }
    }

    /// Distinct (fft_size, interval_ms) groups the spectrum worker must serve.
    /// Empty while TX media priority suppresses RX display.
    pub(crate) fn spectrum_groups(&self) -> Vec<(u32, u32)> {
        if self.tx_media_priority_active() {
            return Vec::new();
        }
        let clients = self.clients.lock_unpoisoned();
        let mut groups: Vec<_> = clients
            .values()
            .filter(|client| client_receives_display_spectrum(client))
            .filter_map(|client| client.state.display_mode.spectrum_group())
            .collect();
        groups.sort_unstable();
        groups.dedup();
        groups
    }

    /// Latest-wins delivery of one row to every client in its group.
    pub(crate) fn publish_spectrum_row(&self, row: Arc<SpectrumRow>, stamp: Option<RxMediaStamp>) {
        self.send_rx_message(
            OutboundMessage::SpectrumRow {
                row,
                sequence: 0,
                credit_blocked: false,
            },
            stamp,
        );
    }

    pub(crate) fn publish_observer_capabilities(&self) {
        self.send_text(format!(
            "rx_nr_capabilities:0,{};",
            crate::wdsp::noise_reduction_capabilities()
        ));
        self.send_text(format!(
            "saturn_ps_correction_caps:{};",
            if self.correction_monitor_available.load(Ordering::Acquire) {
                "wdsp-ampview-v1"
            } else {
                "unavailable"
            }
        ));
        self.send_text(format!(
            "saturn_ps_spectrum_caps:{};",
            if self.rf_monitor_available.load(Ordering::Acquire) {
                "raw-pairs-v1"
            } else {
                "unavailable"
            }
        ));
    }

    fn reset_digital_rx_audio(&self) {
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        if let Some(ingress) = self.digital_ingress.get() {
            ingress.sstv_reset_audio();
            ingress.freedv_rx_reset();
            RxOpusTransport::clear_freedv();
        }
    }

    fn update_digital_rx_context(&self, _model: &RadioModel) {
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        {
            let d = &_model.desired;
            if let Some(ingress) = self.digital_ingress.get() {
                ingress.freedv_rx_context(d);
            }
            let hz = if d.active_vfo == 0 {
                d.vfo_a_hz
            } else {
                d.vfo_b_hz
            };
            let low = d.filter_low_hz.clamp(-32_768, 32_767) as u16;
            let high = d.filter_high_hz.clamp(-32_768, 32_767) as u16;
            let context = ((u64::from(hz) & 0x0fff_ffff) << 36)
                | (d.mode as u64) << 32
                | u64::from(low) << 16
                | u64::from(high);
            if self.digital_rx_context.swap(context, Ordering::Relaxed) != context {
                self.reset_digital_rx_audio();
            }
        }
    }

    pub fn publish_radio_state(&self, model: &RadioModel) {
        self.publish_radio_state_rx(model, None);
    }

    pub(crate) fn publish_radio_state_rx(&self, model: &RadioModel, stamp: Option<RxMediaStamp>) {
        self.update_digital_rx_context(model);
        self.publish_observer_capabilities();
        self.send_text(format!("vfo:0,0,{};", model.desired.vfo_a_hz));
        self.send_text(format!("vfo:0,1,{};", model.desired.vfo_b_hz));
        self.send_text(format!(
            "vfo_active:0,{};",
            if model.desired.active_vfo == 0 {
                "A"
            } else {
                "B"
            }
        ));
        self.send_text(format!("split:0,{};", model.desired.split_enabled));
        self.send_text(format!("split_enable:0,{};", model.desired.split_enabled));
        self.send_text(format!("dds:0,{};", model.desired.iq_center_hz));
        self.send_text(format!("rx_adc:0,{};", model.desired.ddc0_adc));
        self.send_text(format!(
            "rx_antenna:0,{};",
            model.desired.rx_antenna.max(1).min(3)
        ));
        self.send_text(format!(
            "rx_attenuation:0,{};",
            model.desired.rx_attenuation_db
        ));
        self.send_text(format!(
            "iq_samplerate:{};",
            model.desired.ddc0_sample_rate_khz as u32 * 1000
        ));
        self.send_text(format!(
            "if_limits:-{},{};",
            model.desired.ddc0_sample_rate_khz as u32 * 500,
            model.desired.ddc0_sample_rate_khz as u32 * 500
        ));
        self.send_text(format!("modulation:0,{};", model.desired.mode));
        self.send_text(format!("rx_volume:0,0,{:.1};", model.desired.rx_volume_db));
        self.send_text(format!("rx_ssql:0,{};", model.desired.rx_ssql_enabled));
        self.send_text(format!(
            "rx_ssql_threshold:0,{:.0};",
            model.desired.rx_ssql_threshold
        ));
        self.send_text(format!(
            "rx_nr:0,{};",
            model.desired.rx_noise_reduction_mode != NoiseReductionMode::Off
        ));
        self.send_text(format!(
            "rx_nr_mode:0,{};",
            model.desired.rx_noise_reduction_mode
        ));
        self.send_text(format!(
            "rx_nr_effective:0,{};",
            crate::wdsp::effective_noise_reduction(model.desired.rx_noise_reduction_mode)
        ));
        self.send_text(format!(
            "rx_nr_level:0,{:.0};",
            model.desired.rx_noise_reduction_level
        ));
        self.send_text(format!(
            "rx_nr2_gain_method:0,{};",
            model.desired.rx_nr2_gain_method
        ));
        self.send_text(format!(
            "rx_nr2_npe_method:0,{};",
            model.desired.rx_nr2_npe_method
        ));
        self.send_text(format!(
            "rx_nr2_post_filter:0,{};",
            model.desired.rx_nr2_post_filter_enabled
        ));
        self.send_text(format!(
            "rx_wbfm_supported:0,{};",
            crate::wdsp::wbfm_supported()
        ));
        self.send_text(format!(
            "rx_wbfm_deemphasis:0,{};",
            model.desired.rx_wbfm_deemphasis
        ));
        self.send_rx_message(
            OutboundMessage::Text(format!(
                "rx_wbfm_stereo:0,{};",
                model.observed.rx_wbfm_stereo_detected
            )),
            stamp.clone(),
        );
        self.send_text(format!(
            "rx_filter_band:0,{},{};",
            model.desired.filter_low_hz, model.desired.filter_high_hz
        ));
        self.send_text(format!("rx_nb:0,{};", model.desired.nb_mode));
        self.send_text(format!(
            "rx_nb_threshold:0,{:.2};",
            model.desired.nb_threshold
        ));
        self.send_text(format!("rx_anr_taps:0,{};", model.desired.rx_anr_taps));
        self.send_text(format!("rx_anr_delay:0,{};", model.desired.rx_anr_delay));
        self.send_text(format!("rx_anr_gain:0,{:.6};", model.desired.rx_anr_gain));
        self.send_text(format!(
            "rx_anr_leakage:0,{:.6};",
            model.desired.rx_anr_leakage
        ));
        self.send_text(format!("rx_anf:0,{};", model.desired.anf_enabled));
        self.send_text(format!("rx_anf_taps:0,{};", model.desired.rx_anf_taps));
        self.send_text(format!("rx_anf_delay:0,{};", model.desired.rx_anf_delay));
        self.send_text(format!("rx_anf_gain:0,{:.6};", model.desired.rx_anf_gain));
        self.send_text(format!(
            "rx_anf_leakage:0,{:.6};",
            model.desired.rx_anf_leakage
        ));
        self.send_text(format!("rx_agc:0,{};", model.desired.agc_mode));
        self.send_text(format!("rx_agc_gain:0,{:.0};", model.desired.agc_gain));
        self.send_text(format!(
            "agc_mode:0,{};",
            match model.desired.agc_mode {
                crate::radio_model::AgcMode::Off => "off",
                crate::radio_model::AgcMode::Fast => "fast",
                _ => "normal",
            }
        ));
        self.send_text(format!("agc_gain:0,{:.0};", model.desired.agc_gain));
        self.send_text(format!(
            "rx_nb_enable:0,{};",
            model.desired.nb_mode != crate::radio_model::NoiseBlankerMode::Off
        ));
        self.send_text(format!(
            "rx_nr_enable:0,{};",
            model.desired.rx_noise_reduction_mode != NoiseReductionMode::Off
        ));
        self.send_text(format!("rx_anf_enable:0,{};", model.desired.anf_enabled));
        for message in Self::pa_calibration_messages(model) {
            self.send_text(message);
        }
        self.send_text(format!("tx_drive:0,{};", model.desired.tx_drive));
        self.send_text(format!("drive:0,{};", model.desired.tx_drive));
        self.send_text(format!(
            "remote_tx_rf_enabled:0,{};",
            self.remote_tx_rf_enabled
        ));
        self.send_text(format!("tx_enable:0,{};", self.remote_tx_rf_enabled));
        self.send_text(format!(
            "tx_mic_gain:0,{:.1};",
            model.desired.tx_mic_gain_db
        ));
        self.send_text(format!("trx:0,{};", model.desired.tx_enabled));
        self.send_text(format!(
            "tx_monitor_supported:0,{};tx_monitor:0,{};tx_monitor_level:0,{:.1};",
            model.desired.tx_monitor_available,
            model.desired.tx_monitor_enabled,
            model.desired.tx_monitor_level_db
        ));
        self.send_text(format!(
            "rx_headphones_supported:0,{};rx_headphones:0,{};",
            model.desired.rx_headphones_available, model.desired.rx_headphones_enabled
        ));
        self.send_text(format!("tx_frequency:{};", model.desired.tx_frequency_hz));
        self.send_text(format!("tx_state:0,{};", model.desired.tx_phase));
        self.send_text(format!(
            "tx_filter_band:0,{},{};",
            model.desired.tx_filter_low_hz, model.desired.tx_filter_high_hz
        ));
        self.send_text(format!("rx_eq_enable:0,{};", model.desired.rx_eq_enabled));
        self.send_text(format!("tx_eq_enable:0,{};", model.desired.tx_eq_enabled));
        for i in 1..=10 {
            self.send_text(format!(
                "rx_eq_band:0,{},{};",
                i, model.desired.rx_eq_bands[i]
            ));
            self.send_text(format!(
                "tx_eq_band:0,{},{};",
                i, model.desired.tx_eq_bands[i]
            ));
        }
        self.send_text(format!("tx_cfc_enable:0,{};", model.desired.cfc_enabled));
        self.send_text(format!(
            "tx_cfc_precomp:0,{:.1};",
            model.desired.cfc_precomp_db
        ));
        for i in 0..10 {
            self.send_text(format!(
                "tx_cfc_band:0,{},{:.1};",
                i + 1,
                model.desired.cfc_bands[i]
            ));
        }
        self.send_text(format!(
            "tx_phase_rotator:0,{};",
            model.desired.tx_phase_rotator_enabled
        ));
        self.send_text(format!(
            "tx_phase_rotator_auto:0,{};",
            model.desired.tx_phase_rotator_auto
        ));
        self.send_text(format!(
            "tx_phase_rotator_corner:0,{:.0};",
            model.desired.tx_phase_rotator_corner_hz
        ));
        self.send_text(format!(
            "tx_puresignal:0,{};",
            model.desired.pure_signal_enabled
        ));
        self.send_text(format!(
            "tx_puresignal_auto_attenuate:0,{};",
            model.desired.pure_signal_auto_attenuate
        ));
        self.send_text(format!(
            "tx_puresignal_attenuation:0,{};",
            model.desired.pure_signal_attenuation_db
        ));
        self.send_text(format!(
            "tx_puresignal_state:0,{};",
            model.observed.pure_signal_state
        ));
        self.send_text(format!(
            "tx_puresignal_feedback:0,{};",
            model.observed.pure_signal_feedback_level
        ));
        self.send_text(format!(
            "tx_puresignal_calibration_count:0,{};",
            model.observed.pure_signal_calibration_count
        ));
        self.send_text(format!(
            "tx_puresignal_correcting:0,{};",
            model.observed.pure_signal_correcting
        ));
        self.send_text(format!(
            "tx_puresignal_max_tx:0,{:.4};",
            model.observed.pure_signal_max_tx
        ));
        self.send_text(format!(
            "tx_puresignal_feedback_packets:0,{};",
            model.observed.pure_signal_feedback_packets
        ));
        self.send_text(format!(
            "tx_puresignal_feedback_gaps:0,{};",
            model.observed.pure_signal_feedback_gaps
        ));
        self.send_text(format!("tx_two_tone:0,{};", model.desired.two_tone_enabled));
        self.send_text(format!(
            "tx_two_tone_freq1:0,{:.0};",
            model.desired.tx_two_tone_freq1_hz
        ));
        self.send_text(format!(
            "tx_two_tone_freq2:0,{:.0};",
            model.desired.tx_two_tone_freq2_hz
        ));
        self.send_text(format!(
            "tx_two_tone_level_db:0,{:.1};",
            model.desired.tx_two_tone_level_db
        ));
        self.send_text(format!(
            "tx_two_tone_invert_lsb:0,{};",
            model.desired.tx_two_tone_invert_lsb
        ));
        self.send_text(format!(
            "tx_two_tone_delay_ms:0,{};",
            model.desired.tx_two_tone_delay_ms
        ));
        self.send_text(format!(
            "tx_noise_gate:0,{};",
            model.desired.tx_noise_gate_enabled
        ));
        self.send_text(format!(
            "tx_noise_gate_threshold:0,{:.1};",
            model.desired.tx_noise_gate_threshold_db
        ));
        self.send_text(format!("tx_dexp:0,{};", model.desired.tx_dexp_enabled));
        self.send_text(format!(
            "tx_dexp_threshold:0,{:.1};",
            model.desired.tx_dexp_threshold_db
        ));
        self.send_text(format!(
            "tx_dexp_expansion:0,{:.1};",
            model.desired.tx_dexp_expansion_db
        ));
        self.send_text(format!(
            "tx_speech_processor:0,{};",
            model.desired.tx_speech_processor_enabled
        ));
        self.send_text(format!(
            "tx_speech_processor_gain:0,{:.1};",
            model.desired.tx_speech_processor_gain_db
        ));
        self.send_text(format!("tx_cessb:0,{};", model.desired.tx_cessb_enabled));
        self.send_text(format!("rx_fft_size:0,{};", model.desired.rx_fft_size));
        self.send_text(format!(
            "rx_low_latency:0,{};",
            model.desired.rx_low_latency
        ));
        self.send_text(format!("tx_fft_size:0,{};", model.desired.tx_fft_size));
        self.send_text(format!(
            "tx_low_latency:0,{};",
            model.desired.tx_low_latency
        ));
        self.send_text("tune:0,false;".to_string());
        self.publish_telemetry_rx(model, stamp);
    }

    fn pa_calibration_messages(model: &RadioModel) -> [String; 2] {
        let profile = model.desired.tx_pa_calibration;
        let drive = match profile.gain(model.desired.tx_frequency_hz) {
            Some(gain) => {
                let band = crate::pa_calibration::BAND_NAMES
                    [crate::pa_calibration::band_index(model.desired.tx_frequency_hz).unwrap()];
                format!(
                    "tx_pa_drive:0,{},{},{},{},{gain};",
                    model.desired.tx_frequency_hz,
                    model.desired.tx_drive,
                    profile.drive(model.desired.tx_drive, model.desired.tx_frequency_hz, 68),
                    band
                )
            }
            None => "tx_pa_drive:0,legacy;".into(),
        };
        [
            format!(
                "tx_pa_calibration_supported:0,true;tx_pa_calibration:0,{};",
                profile.wire()
            ),
            drive,
        ]
    }

    pub fn publish_standard_radio_state_to(&self, client_id: u64, model: &RadioModel) {
        for message in Self::pa_calibration_messages(model) {
            self.send_text_to(client_id, message);
        }
        let agc_mode = match model.desired.agc_mode {
            crate::radio_model::AgcMode::Off => "off",
            crate::radio_model::AgcMode::Fast => "fast",
            _ => "normal",
        };
        for message in [
            format!("dds:0,{};", model.desired.iq_center_hz),
            format!("vfo:0,0,{};", model.desired.vfo_a_hz),
            format!("vfo:0,1,{};", model.desired.vfo_b_hz),
            format!("modulation:0,{};", model.desired.mode),
            format!("trx:0,{};", model.desired.tx_enabled),
            format!("drive:0,{};", model.desired.tx_drive),
            format!("split_enable:0,{};", model.desired.split_enabled),
            format!(
                "rx_filter_band:0,{},{};",
                model.desired.filter_low_hz, model.desired.filter_high_hz
            ),
            format!("agc_mode:0,{agc_mode};"),
            format!("agc_gain:0,{:.0};", model.desired.agc_gain),
            format!(
                "rx_nb_enable:0,{};",
                model.desired.nb_mode != crate::radio_model::NoiseBlankerMode::Off
            ),
            format!(
                "rx_nr_enable:0,{};",
                model.desired.rx_noise_reduction_mode != NoiseReductionMode::Off
            ),
            format!("rx_anf_enable:0,{};", model.desired.anf_enabled),
            format!("tx_enable:0,{};", self.remote_tx_rf_enabled),
            format!("tx_frequency:{};", model.desired.tx_frequency_hz),
        ] {
            self.send_text_to(client_id, message);
        }
    }

    pub fn publish_tuning_state(&self, model: &RadioModel) {
        self.update_digital_rx_context(model);
        self.send_text(format!("vfo:0,0,{};", model.desired.vfo_a_hz));
        self.send_text(format!("vfo:0,1,{};", model.desired.vfo_b_hz));
        self.send_text(format!(
            "vfo_active:0,{};",
            if model.desired.active_vfo == 0 {
                "A"
            } else {
                "B"
            }
        ));
        self.send_text(format!("split:0,{};", model.desired.split_enabled));
        self.send_text(format!("split_enable:0,{};", model.desired.split_enabled));
        self.send_text(format!("dds:0,{};", model.desired.iq_center_hz));
        self.send_text(format!("tx_frequency:{};", model.desired.tx_frequency_hz));
    }

    pub fn publish_tx_state(&self, model: &RadioModel) {
        self.send_text(format!("trx:0,{};", model.desired.tx_enabled));
        self.send_text(format!("tx_state:0,{};", model.desired.tx_phase));
    }

    /// Dispatch acceptance is configuration evidence, never proof of native
    /// generation, completed output, keying or RF. No client can arm from it.
    pub(crate) fn publish_two_tone_result(
        &self,
        requested: bool,
        accepted: bool,
        reason: &str,
        enabled: bool,
    ) {
        self.send_safety_text(format!(
            "tx_two_tone_result:0,{requested},{},{reason},{enabled};",
            if accepted { "accepted" } else { "rejected" }
        ));
        self.send_text(format!("tx_two_tone:0,{enabled};"));
    }

    pub fn publish_puresignal_status(&self, model: &RadioModel) {
        self.send_text(format!(
            "tx_puresignal_attenuation:0,{};",
            model.desired.pure_signal_attenuation_db
        ));
        self.send_text(format!(
            "tx_puresignal_state:0,{};",
            model.observed.pure_signal_state
        ));
        self.send_text(format!(
            "tx_puresignal_feedback:0,{};",
            model.observed.pure_signal_feedback_level
        ));
        self.send_text(format!(
            "tx_puresignal_calibration_count:0,{};",
            model.observed.pure_signal_calibration_count
        ));
        self.send_text(format!(
            "tx_puresignal_correcting:0,{};",
            model.observed.pure_signal_correcting
        ));
        self.send_text(format!(
            "tx_puresignal_max_tx:0,{:.4};",
            model.observed.pure_signal_max_tx
        ));
        self.send_text(format!(
            "tx_puresignal_feedback_packets:0,{};",
            model.observed.pure_signal_feedback_packets
        ));
        self.send_text(format!(
            "tx_puresignal_feedback_gaps:0,{};",
            model.observed.pure_signal_feedback_gaps
        ));
    }

    pub fn publish_telemetry(&self, model: &RadioModel) {
        self.publish_telemetry_rx(model, None);
    }

    pub(crate) fn publish_telemetry_rx(&self, model: &RadioModel, stamp: Option<RxMediaStamp>) {
        let rx_text = |text| self.send_rx_message(OutboundMessage::Text(text), stamp.clone());
        self.send_text(format!(
            "rx_nr_effective:0,{};",
            crate::wdsp::effective_noise_reduction(model.desired.rx_noise_reduction_mode)
        ));
        rx_text(format!(
            "rx_nnr_model:0,{};",
            model.observed.rx_nnr_model_slot.unwrap_or(-1)
        ));
        rx_text(format!(
            "rx_wbfm_stereo:0,{};",
            model.observed.rx_wbfm_stereo_detected
        ));
        if let Some(meter_dbm) = model.observed.ddc0_meter_dbm {
            rx_text(format!("rx_smeter:0,0,{meter_dbm:.1};"));
            rx_text(format!("rx_channel_sensors:0,0,{meter_dbm:.1};"));
        }
        if let Some(packet) = model.observed.high_priority.as_ref() {
            let fwd_watts =
                saturn_adc_to_watts(packet.forward_power, 32, self.tx_power_meter_scale);
            let rev_watts =
                saturn_adc_to_watts(packet.reverse_power, 28, self.tx_power_meter_scale);
            self.send_text(format!("tx_power:0,{:.1};", fwd_watts));
            self.send_text(format!("tx_reflected_power:0,{:.1};", rev_watts));
            self.send_text(format!(
                "swr:0,{:.2};",
                calculate_swr_watts(fwd_watts, rev_watts)
            ));
            let swr = calculate_swr_watts(fwd_watts, rev_watts);
            let mic_db = model.observed.tx_mic_peak_db.unwrap_or(-120.0);
            self.send_text(format!(
                "tx_sensors:0,{mic_db:.1},{fwd_watts:.1},{fwd_watts:.1},{swr:.2};"
            ));
        } else if let (Some(fwd_watts), Some(rev_watts), Some(swr)) = (
            model.observed.tx_forward_watts,
            model.observed.tx_reflected_watts,
            model.observed.tx_swr,
        ) {
            self.send_text(format!("tx_power:0,{fwd_watts:.1};"));
            self.send_text(format!("tx_reflected_power:0,{rev_watts:.1};"));
            self.send_text(format!("swr:0,{swr:.2};"));
            let mic_db = model.observed.tx_mic_peak_db.unwrap_or(-120.0);
            self.send_text(format!(
                "tx_sensors:0,{mic_db:.1},{fwd_watts:.1},{fwd_watts:.1},{swr:.2};"
            ));
        }
        self.send_text(format!(
            "adc_overload:0,{},{},{};",
            model.observed.adc_overflows, model.observed.adc1_peak, model.observed.adc2_peak
        ));
        if let (Some(peak), Some(avg), Some(gain)) = (
            model.observed.tx_alc_peak_db,
            model.observed.tx_alc_avg_db,
            model.observed.tx_alc_gain_db,
        ) {
            self.send_text(format!("tx_alc:0,{peak:.1},{avg:.1},{gain:.1};"));
        }
        if let (Some(peak), Some(avg)) = (
            model.observed.tx_comp_peak_db,
            model.observed.tx_comp_avg_db,
        ) {
            self.send_text(format!("tx_comp:0,{peak:.1},{avg:.1};"));
        }
        if let Some(peak) = model.observed.tx_mic_peak_db {
            self.send_text(format!("tx_mic_peak:0,{peak:.1};"));
        }
        let drops = self.drop_count.swap(0, Ordering::Relaxed);
        if drops > 0 {
            self.send_text(format!("rx_drops:{drops};"));
        }
    }

    pub fn publish_scheduler_telemetry(&self, snapshot: &TciClientSnapshot) {
        self.send_text(format!(
            "rx_opus_ingress:0,{},{};",
            snapshot.rx_opus_overflow_samples_total, snapshot.rx_opus_contention_drops_total,
        ));
        self.send_text(format!(
            "remote_backpressure:0,{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{};",
            snapshot.safety_enqueue_to_write_p50_us,
            snapshot.safety_enqueue_to_write_p95_us,
            snapshot.safety_enqueue_to_write_p99_us,
            snapshot.control_enqueue_to_write_p50_us,
            snapshot.control_enqueue_to_write_p95_us,
            snapshot.control_enqueue_to_write_p99_us,
            snapshot.display_replaced_per_sec,
            snapshot.display_dropped_per_sec,
            snapshot.audio_dropped_per_sec,
            snapshot.audio_seq_gap_count,
            snapshot.audio_panic_drain_count,
            snapshot.send_blocked_ms,
            snapshot.outbound_high_watermark_bytes,
            snapshot.safety_queue_depth_overflow_count,
            snapshot.tcp_outq_high_watermark_bytes,
            snapshot.display_rate_limited_per_sec,
            snapshot.outbound_queued_bytes,
            snapshot.active_connections,
            snapshot.connection_limit,
            snapshot.rejected_connections,
            snapshot.connection_high_watermark,
            snapshot.control_replaced_per_sec,
            snapshot.control_dropped_per_sec,
            snapshot.control_queue_high_watermark,
            snapshot.command_queue_depth,
            snapshot.command_queue_high_watermark,
            snapshot.command_control_coalesced,
            snapshot.command_control_dropped,
            snapshot.command_mic_dropped
        ));
    }

    pub fn publish_tx_uplink_telemetry(&self, snapshot: &TciClientSnapshot) {
        self.send_text(format!(
            "remote_tx_uplink:0,{},{},{},{},{},{},{},{},{},{};",
            if snapshot.tx_uplink_degraded { 1 } else { 0 },
            snapshot.tx_mic_browser_dropped_count,
            snapshot.tx_uplink_buffered_bytes,
            snapshot.tx_uplink_buffered_high_watermark_bytes,
            snapshot.tx_mic_last_arrived_seq,
            snapshot.tx_mic_seq_gap_count,
            snapshot.tx_mic_age_ms,
            snapshot.tx_codec_decode_error_count,
            snapshot.tx_codec_stale_drop_count,
            snapshot.tx_codec_release_flush_count
        ));
    }

    pub fn publish_saturn_pong(&self, client_id: u64, nonce: &str, sent_at: &str) {
        self.send_text_to(client_id, format!("saturn_pong:{nonce},{sent_at};"));
        #[cfg(feature = "managed-puresignal")]
        {
            let (boot, now) = crate::rf_monitor::clock();
            self.send_text_to(
                client_id,
                format!("saturn_ps_spectrum_clock:{nonce},{boot},{now};"),
            );
        }
    }

    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn publish_rf_spectrum(&self, text: String) {
        if text.len() <= 24_000 {
            self.send_message(OutboundMessage::RfSpectrum {
                text: text.into(),
                enqueued: Instant::now(),
            });
        }
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn set_rf_monitor_available(&self) {
        self.rf_monitor_available.store(true, Ordering::Release);
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn set_correction_monitor_available(&self) {
        self.correction_monitor_available
            .store(true, Ordering::Release);
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn publish_ps_correction(&self, text: String) {
        if text.len() <= 160_000 {
            self.send_message(OutboundMessage::PsCorrection {
                text: text.into(),
                enqueued: Instant::now(),
            });
        }
    }

    pub fn is_operator(&self, client_id: u64) -> bool {
        client_id != 0 && self.operator_client_id.load(Ordering::SeqCst) == client_id
    }

    pub fn publish_satp_reply(&self, client_id: u64, text: String) {
        self.send_text_to(client_id, text);
    }

    pub fn publish_satp_not_ready(&self) {
        self.send_safety_text("tx_fault:0,satp_not_ready;".into());
    }

    pub(crate) fn publish_pa_calibration_rejection(&self) {
        self.send_text("tx_pa_calibration_result:0,rejected,InvalidProfileOrTxActive;".into());
    }

    pub fn publish_tx_power_trip(&self, forward_watts: f32, limit_watts: f32) {
        self.send_safety_text(tx_power_trip_fault_message(forward_watts, limit_watts));
    }

    pub fn publish_tx_uplink_late(&self, age_ms: u64, limit_ms: u64) {
        self.send_safety_text(tx_uplink_late_fault_message(age_ms, limit_ms));
    }

    pub fn publish_tx_control_watchdog(&self, silence_ms: u64, limit_ms: u64) {
        self.send_safety_text(tx_control_watchdog_fault_message(silence_ms, limit_ms));
    }

    pub fn publish_iq_frame(&self, sample_rate_hz: u32, iq_samples: &[f32]) {
        if !self.is_iq_stream_enabled() {
            return;
        }
        if !self.should_publish_display_frame() {
            self.display_rate_limited_count
                .fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.send_message(OutboundMessage::IqFrame {
            receiver: 0,
            sample_rate: sample_rate_hz,
            iq_samples: iq_samples.to_vec(),
        });
    }

    /// Publish an IQ frame whose caller has already aggregated the stream to
    /// the desired display cadence. Direct-XDMA uses this path so the generic
    /// snapshot rate limiter cannot discard most of a full-rate IQ stream.
    pub fn publish_full_rate_iq_frame(&self, sample_rate_hz: u32, iq_samples: &[f32]) -> bool {
        self.publish_rx_full_rate_iq_frame(sample_rate_hz, iq_samples, None)
    }

    pub(crate) fn publish_rx_full_rate_iq_frame(
        &self,
        sample_rate_hz: u32,
        iq_samples: &[f32],
        stamp: Option<RxMediaStamp>,
    ) -> bool {
        if !self.is_iq_stream_enabled() {
            return false;
        }

        self.send_rx_message(
            OutboundMessage::FullRateIqFrame {
                receiver: 0,
                sample_rate: sample_rate_hz,
                iq_samples: iq_samples.to_vec(),
            },
            stamp,
        ) != 0
    }

    pub fn publish_tx_iq_frame(&self, sample_rate_hz: u32, iq_samples: &[f32]) {
        if !self.is_iq_stream_enabled()
            || !self.tx_media_priority_active.load(Ordering::Acquire)
            || iq_samples.is_empty()
            || !iq_samples.len().is_multiple_of(2)
            || iq_samples.len() > 8192
        {
            return;
        }
        let interval = self.display_frame_interval.max(Duration::from_millis(100));
        if !display_frame_due_at(
            &mut self.last_tx_display_frame_at.lock_unpoisoned(),
            interval,
            Instant::now(),
        ) {
            self.display_rate_limited_count
                .fetch_add(1, Ordering::Relaxed);
            return;
        }

        self.send_message(OutboundMessage::TxIqFrame {
            receiver: 0,
            sample_rate: sample_rate_hz,
            iq_samples: iq_samples.to_vec(),
        });
    }

    pub fn publish_audio_started(&self, sample_rate_hz: u32) {
        let clients = self.clients.lock_unpoisoned();
        for client in clients.values() {
            if !client.state.audio_stream_enabled {
                continue;
            }
            let (rate_hz, channels) = self.effective_audio_profile(&client.state, sample_rate_hz);
            let message = OutboundMessage::Text(format!(
                "audio_start:0;audio_samplerate:{rate_hz};audio_stream_channels:{channels};"
            ));
            if !client_wants_outbound_message(client, &message, false) {
                continue;
            }
            let drops = client.outbound.enqueue(message);
            self.drop_count.fetch_add(drops, Ordering::Relaxed);
        }
    }

    // Skip a publication number so the next 12 kHz packet starts with a
    // clean filter even if no audio was published during the discontinuity.
    pub(crate) fn break_pcm_continuity(&self) {
        self.rx_pcm_frame.fetch_add(1, Ordering::Relaxed);
    }

    pub fn publish_audio_stopped(&self) {
        self.break_pcm_continuity();
        self.reset_digital_rx_audio();
        self.send_text("audio_stop:0;".to_string());
    }

    pub fn publish_audio_frame(&self, sample_rate_hz: u32, audio_samples: &[f32], volume_db: f64) {
        self.publish_rx_audio_frame(sample_rate_hz, audio_samples, volume_db, None);
    }

    pub(crate) fn publish_rx_audio_frame(
        &self,
        sample_rate_hz: u32,
        audio_samples: &[f32],
        volume_db: f64,
        stamp: Option<RxMediaStamp>,
    ) {
        if stamp.as_ref().is_some_and(|stamp| !stamp.current()) {
            return;
        }
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        if !self.tx_media_priority_active() {
            if let Some(ingress) = self.digital_ingress.get() {
                ingress.sstv_audio(sample_rate_hz, audio_samples);
            }
        }
        if !self.is_audio_stream_enabled() {
            return;
        }

        let frame = self.rx_pcm_frame.fetch_add(1, Ordering::Relaxed);
        let priority = self.tx_media_priority_active();
        let publish = |digital: Option<(u64, &[f32])>| {
            let drops = enqueue_rx_audio_for_clients(
                &self.clients,
                sample_rate_hz,
                audio_samples,
                self.rx_audio_transport_rate_hz,
                self.rx_audio_transport_channels,
                priority,
                volume_db,
                digital,
                stamp.clone(),
                frame,
            );
            self.drop_count.fetch_add(drops, Ordering::Relaxed);
        };
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        if let Some(ingress) = self
            .digital_ingress
            .get()
            .filter(|i| !priority && i.freedv_listening())
        {
            thread_local! {
                static DECODED_AUDIO: std::cell::RefCell<Vec<f32>> = const { std::cell::RefCell::new(Vec::new()) };
            }
            DECODED_AUDIO.with(|scratch| {
                let mut decoded = scratch.borrow_mut();
                decoded.resize(audio_samples.len(), 0.0);
                decoded.fill(0.0);
                let client = ingress.freedv_rx_audio(sample_rate_hz, audio_samples, &mut decoded);
                publish(client.map(|client| (client, decoded.as_slice())));
            });
            return;
        }
        publish(None);
    }

    fn effective_audio_profile(&self, state: &ClientState, source_rate_hz: u32) -> (u32, u32) {
        if state.rx_audio_codec == RxAudioCodec::Opus {
            return (48_000, state.audio_channels.clamp(1, 2));
        }
        effective_rx_audio_transport_profile(
            state.audio_sample_rate_hz,
            state.audio_channels,
            source_rate_hz,
            self.rx_audio_transport_rate_hz,
            self.rx_audio_transport_channels,
        )
    }

    fn is_iq_stream_enabled(&self) -> bool {
        self.clients
            .lock()
            .unwrap()
            .values()
            .any(|client| client.state.iq_stream_enabled)
    }

    fn should_publish_display_frame(&self) -> bool {
        if self.display_frame_interval.is_zero() {
            return true;
        }
        let now = Instant::now();
        let mut last = self.last_display_frame_at.lock_unpoisoned();
        if last
            .map(|sent_at| now.duration_since(sent_at) >= self.display_frame_interval)
            .unwrap_or(true)
        {
            *last = Some(now);
            true
        } else {
            false
        }
    }

    fn is_audio_stream_enabled(&self) -> bool {
        self.clients
            .lock()
            .unwrap()
            .values()
            .any(|client| client.state.audio_stream_enabled)
    }

    fn send_text(&self, text: String) {
        self.send_message(OutboundMessage::Text(text));
    }
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn publish_shared_control_unavailable(&self, reason: &str) {
        self.send_text(format!("saturn_shared_control_reject:{reason};"));
    }

    fn send_safety_text(&self, text: String) {
        self.send_message(OutboundMessage::SafetyText(text));
    }

    fn send_text_to(&self, client_id: u64, text: String) {
        self.send_message_to(client_id, OutboundMessage::Text(text));
    }

    fn send_message_to(&self, client_id: u64, message: OutboundMessage) {
        if let Some(outbound) = self
            .clients
            .lock()
            .unwrap()
            .get(&client_id)
            .map(|client| client.outbound.clone())
        {
            let drops = outbound.enqueue(message);
            self.drop_count.fetch_add(drops, Ordering::Relaxed);
        }
    }

    fn send_message(&self, message: OutboundMessage) -> usize {
        self.send_rx_message(message, None)
    }

    fn send_rx_message(&self, message: OutboundMessage, stamp: Option<RxMediaStamp>) -> usize {
        if stamp.as_ref().is_some_and(|stamp| !stamp.current()) {
            return 0;
        }
        let tx_media_priority_active = self.tx_media_priority_active();
        let outbounds: Vec<_> = self
            .clients
            .lock_unpoisoned()
            .values()
            .filter(|client| {
                client_wants_outbound_message(client, &message, tx_media_priority_active)
            })
            .map(|client| client.outbound.clone())
            .collect();
        let recipients = outbounds.len();
        let mut message = Some(message);
        for (index, outbound) in outbounds.into_iter().enumerate() {
            // A normal split session has one eligible media socket. Move the
            // large binary payload into that queue instead of cloning it; only
            // true multi-viewer delivery pays for additional payload copies.
            let queued = if index + 1 == recipients {
                message.take().expect("outbound message is available")
            } else {
                message
                    .as_ref()
                    .expect("outbound message is available")
                    .clone()
            };
            let drops = outbound.enqueue_rx(queued, stamp.clone());
            self.drop_count.fetch_add(drops, Ordering::Relaxed);
        }
        recipients
    }
}
impl Drop for TciFrontend {
    fn drop(&mut self) {
        self.accept_stop.store(true, Ordering::Release);
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        if let Some(ingress) = self.shared_tx.lock_unpoisoned().as_ref() {
            ingress.release();
        }
    }
}

fn enqueue_rx_audio_for_clients(
    clients: &ClientRegistry,
    sample_rate_hz: u32,
    audio_samples: &[f32],
    rate_cap_hz: u32,
    channel_cap: u32,
    tx_media_priority_active: bool,
    volume_db: f64,
    digital: Option<(u64, &[f32])>,
    stamp: Option<RxMediaStamp>,
    frame: u64,
) -> u64 {
    let opus = RxOpusTransport::current();
    let targets = {
        let mut clients = clients.lock_unpoisoned();
        fallback_failed_rx_opus_clients(&mut clients, |channels| {
            opus.map(|transport| transport.available(channels))
                .unwrap_or(false)
        });
        let routing_probe = OutboundMessage::AudioFrame {
            receiver: 0,
            sample_rate: sample_rate_hz,
            channels: 2,
            audio_samples: Vec::new(),
            sequence: 0,
        };
        let digital_media = digital.map(|(operator, _)| {
            split_session_pair_for_client_in_clients(&clients, operator)
                .map_or(operator, |pair| pair.media_client_id)
        });
        clients
            .iter()
            .filter(|(_, client)| {
                client_wants_outbound_message(client, &routing_probe, tx_media_priority_active)
            })
            .map(|(id, client)| {
                let profile = if client.state.rx_audio_codec == RxAudioCodec::Opus {
                    (48_000, client.state.audio_channels.clamp(1, 2))
                } else {
                    effective_rx_audio_transport_profile(
                        client.state.audio_sample_rate_hz,
                        client.state.audio_channels,
                        sample_rate_hz,
                        rate_cap_hz,
                        channel_cap,
                    )
                };
                let pcm = (sample_rate_hz == 48_000 && profile.0 == 12_000)
                    .then(|| client.outbound.take_pcm_packet());
                (
                    client.outbound.clone(),
                    profile,
                    pcm,
                    client.state.rx_audio_gain,
                    client.state.rx_audio_codec,
                    digital_media == Some(*id),
                )
            })
            .collect::<Vec<_>>()
    };

    let mut shaped = BTreeMap::<(u32, u32, bool, bool), OutboundMessage>::new();
    let mut opus_recipients: [[Vec<Arc<ClientOutbound>>; 2]; 2] = Default::default();
    let mut drops = 0u64;
    let samples_for = |uses_digital: bool| {
        if uses_digital {
            digital.map_or(audio_samples, |(_, samples)| samples)
        } else {
            audio_samples
        }
    };
    for (outbound, profile, mut pcm, gain_mode, codec, uses_digital) in targets {
        if codec == RxAudioCodec::Opus {
            opus_recipients[usize::from(uses_digital)][(profile.1.clamp(1, 2) - 1) as usize]
                .push(outbound);
            continue;
        }
        let apply_gain = gain_mode == RxAudioGain::Bridge;
        let message_for = |mut audio_samples: Vec<f32>| {
            if apply_gain {
                apply_rx_volume_to_transport(&mut audio_samples, volume_db);
            }
            OutboundMessage::AudioFrame {
                receiver: 0,
                sample_rate: profile.0,
                channels: profile.1,
                audio_samples,
                sequence: 0,
            }
        };
        // Filter outside the client registry and writer queue locks.
        let message = if let Some(packet) = &mut pcm {
            message_for(rx_pcm::WanPcm::convert(
                &mut packet.filter,
                samples_for(uses_digital),
                profile.1,
                uses_digital,
                &stamp,
                frame,
            ))
        } else {
            // Only stateless conversions can share the per-publication cache.
            shaped
                .entry((profile.0, profile.1, apply_gain, uses_digital))
                .or_insert_with(|| {
                    let samples = shape_stateless_rx_audio(
                        samples_for(uses_digital),
                        sample_rate_hz,
                        2,
                        profile.0,
                        profile.1,
                    );
                    message_for(samples)
                })
                .clone()
        };
        drops = drops.saturating_add(outbound.enqueue_with_pcm(message, stamp.clone(), pcm));
    }
    for (stream, channel_groups) in opus_recipients.into_iter().enumerate() {
        for (index, recipients) in channel_groups.into_iter().enumerate() {
            if recipients.is_empty() {
                continue;
            }
            let uses_digital = stream == 1;
            let transport = if uses_digital {
                RxOpusTransport::current_freedv()
            } else {
                opus
            };
            let channels = index as u32 + 1;
            let count = recipients.len() as u64;
            let samples = shape_stateless_rx_audio(
                samples_for(uses_digital),
                sample_rate_hz,
                2,
                48_000,
                channels,
            );
            if !transport
                .and_then(|transport| transport.profile(channels))
                .map(|profile| profile.offer_rx(&samples, recipients, stamp.clone()))
                .unwrap_or(false)
            {
                drops = drops.saturating_add(count);
            }
        }
    }
    drops
}

fn fallback_failed_rx_opus_clients(
    clients: &mut BTreeMap<u64, ClientConnection>,
    available: impl Fn(u32) -> bool,
) {
    let fallback_ids = clients
        .iter()
        .filter(|(_, client)| {
            client.state.rx_audio_codec == RxAudioCodec::Opus
                && !available(client.state.audio_channels.clamp(1, 2))
        })
        .map(|(&id, _)| id)
        .collect::<Vec<_>>();
    let mut echo_ids = Vec::new();
    for id in fallback_ids {
        let control_id = split_session_pair_for_client_in_clients(clients, id)
            .map(|pair| pair.control_client_id)
            .unwrap_or(id);
        if let Some(client) = clients.get_mut(&id) {
            client.outbound.clear_audio();
            client.state.rx_audio_codec = RxAudioCodec::Pcm;
        }
        if let Some(control) = clients.get_mut(&control_id) {
            control.state.rx_audio_codec = RxAudioCodec::Pcm;
        }
        echo_ids.push(control_id);
    }
    echo_ids.sort_unstable();
    echo_ids.dedup();
    for id in echo_ids {
        if let Some(control) = clients.get(&id) {
            control
                .outbound
                .enqueue(OutboundMessage::Text("audio_codec:pcm;".into()));
        }
    }
}
