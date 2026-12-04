use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tungstenite::error::Error as WsError;
use tungstenite::handshake::server::{Callback, Request, Response};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{accept_hdr_with_config, HandshakeError, Message, WebSocket};

use crate::radio_model::{NoiseReductionMode, RadioModel};
use crate::sync_ext::MutexExt;
use crate::tx_codec::{tx_codec_frame_is_stale, TxCodecDecoder, TxCodecRuntimeFlags, TxMicCodec};

use super::*;

/// How a client receives the RX display. Every client starts as `RawIq`,
/// which is today's full-rate IQ stream byte-for-byte. Only a client that
/// explicitly negotiates `saturn_display:spectrum` receives server rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DisplayMode {
    #[default]
    RawIq,
    Spectrum {
        fft_size: u32,
        interval_ms: u32,
    },
}

impl DisplayMode {
    pub(crate) fn spectrum_group(self) -> Option<(u32, u32)> {
        match self {
            Self::RawIq => None,
            Self::Spectrum {
                fft_size,
                interval_ms,
            } => Some((fft_size, interval_ms)),
        }
    }

    pub(crate) fn echo_message(self) -> String {
        match self {
            Self::RawIq => "saturn_display:0,iq;".to_string(),
            Self::Spectrum {
                fft_size,
                interval_ms,
            } => format!("saturn_display:0,spectrum,{fft_size},{interval_ms};"),
        }
    }
}

pub(crate) const DISPLAY_SPECTRUM_CAPS_MESSAGE: &str = "saturn_display_caps:spectrum_u8;";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RxAudioGain {
    #[default]
    Bridge,
    Client,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RxAudioCodec {
    #[default]
    Pcm,
    Opus,
}

/// Per-bridge display capabilities handed to every client thread.
#[derive(Clone, Debug, Default)]
pub(crate) struct DisplayTransport {
    pub(crate) spectrum_supported: bool,
    pub(crate) spectrum_stats: Arc<SpectrumTransportStats>,
}

#[derive(Clone, Debug)]
pub(crate) struct ClientState {
    pub(crate) hardware_ptt: Option<HardwarePttPermit>,
    pub(crate) rx_trace_request_at: [Option<Instant>; 2],
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    pub(crate) authorization_live: Arc<std::sync::atomic::AtomicBool>,
    /// Only trusted loopback clients may become the radio operator. Raw TCI
    /// sessions accepted from the LAN are accessory/viewer sessions: they can
    /// observe frequency, mode, meters, and TX state but cannot control RF.
    pub(crate) operator_eligible: bool,
    pub(crate) iq_stream_enabled: bool,
    pub(crate) audio_stream_enabled: bool,
    pub(crate) audio_sample_rate_hz: u32,
    pub(crate) audio_frame_float_count: u32,
    pub(crate) audio_channels: u32,
    pub(crate) rx_audio_gain: RxAudioGain,
    pub(crate) rx_audio_codec: RxAudioCodec,
    pub(crate) audio_seq_gap_count: u64,
    pub(crate) tx_uplink_degraded: bool,
    pub(crate) tx_mic_browser_last_seq: u32,
    pub(crate) tx_mic_browser_dropped_count: u64,
    pub(crate) tx_uplink_buffered_bytes: u64,
    pub(crate) tx_uplink_buffered_high_watermark_bytes: u64,
    pub(crate) tx_mic_last_arrived_seq: u32,
    pub(crate) tx_mic_seq_gap_count: u64,
    pub(crate) tx_mic_last_arrived_at: Option<Instant>,
    pub(crate) tx_codec_caps: BTreeSet<TxMicCodec>,
    pub(crate) tx_codec_active: TxMicCodec,
    pub(crate) tx_codec_negotiated_at: Option<Instant>,
    pub(crate) tx_codec_runtime_flags: TxCodecRuntimeFlags,
    pub(crate) tx_codec_decoder: Arc<Mutex<TxCodecDecoder>>,
    pub(crate) tx_codec_degraded: bool,
    pub(crate) tx_codec_decode_error_count: u64,
    /// Numeric controls refused because they were NaN or infinite.
    pub(crate) non_finite_control_count: u64,
    pub(crate) tx_codec_decode_error_window_started_at: Option<Instant>,
    pub(crate) tx_codec_decode_error_window_count: u64,
    pub(crate) tx_codec_stale_drop_count: u64,
    pub(crate) tx_codec_release_flush_count: u64,
    pub(crate) split: Option<SplitClientMetadata>,
    /// Lane declared by the websocket request path (`/control`, `/media`) at
    /// connect time, before the in-band `session_lane` command arrives. The
    /// same-origin proxy dials with these paths; direct clients use `/` and
    /// stay on the legacy any-lane behavior.
    pub(crate) connect_lane_hint: Option<SplitSocketKind>,
    pub(crate) display_mode: DisplayMode,
    /// Set at registration from the backend; P2 never offers spectrum rows.
    pub(crate) display_spectrum_supported: bool,
}

impl Default for ClientState {
    fn default() -> Self {
        Self::with_tx_codec_runtime_flags(TxCodecRuntimeFlags::default())
    }
}

impl ClientState {
    pub(crate) fn with_tx_codec_runtime_flags(tx_codec_runtime_flags: TxCodecRuntimeFlags) -> Self {
        Self {
            hardware_ptt: None,
            rx_trace_request_at: [None; 2],
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            authorization_live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            operator_eligible: true,
            iq_stream_enabled: false,
            audio_stream_enabled: false,
            audio_sample_rate_hz: 48_000,
            audio_frame_float_count: 2048,
            audio_channels: 2,
            rx_audio_gain: RxAudioGain::Bridge,
            rx_audio_codec: RxAudioCodec::Pcm,
            audio_seq_gap_count: 0,
            tx_uplink_degraded: false,
            tx_mic_browser_last_seq: 0,
            tx_mic_browser_dropped_count: 0,
            tx_uplink_buffered_bytes: 0,
            tx_uplink_buffered_high_watermark_bytes: 0,
            tx_mic_last_arrived_seq: 0,
            tx_mic_seq_gap_count: 0,
            tx_mic_last_arrived_at: None,
            tx_codec_caps: BTreeSet::from([TxMicCodec::Pcm]),
            tx_codec_active: TxMicCodec::Pcm,
            tx_codec_negotiated_at: None,
            tx_codec_runtime_flags,
            tx_codec_decoder: Arc::new(Mutex::new(TxCodecDecoder::new_with_flags(
                TxMicCodec::Pcm,
                tx_codec_runtime_flags,
            ))),
            tx_codec_degraded: false,
            tx_codec_decode_error_count: 0,
            non_finite_control_count: 0,
            tx_codec_decode_error_window_started_at: None,
            tx_codec_decode_error_window_count: 0,
            tx_codec_stale_drop_count: 0,
            tx_codec_release_flush_count: 0,
            split: None,
            connect_lane_hint: None,
            display_mode: DisplayMode::RawIq,
            display_spectrum_supported: false,
        }
    }
}

pub(crate) fn lane_hint_for_request_path(path: &str) -> Option<SplitSocketKind> {
    match path {
        "/control" => Some(SplitSocketKind::Control),
        "/media" => Some(SplitSocketKind::Media),
        _ => None,
    }
}

#[derive(Clone)]
pub(crate) struct ClientConnection {
    pub(crate) outbound: Arc<ClientOutbound>,
    pub(crate) state: ClientState,
}

pub(crate) type ClientRegistry = Arc<Mutex<BTreeMap<u64, ClientConnection>>>;

pub(crate) const MAX_TCI_INBOUND_MESSAGE_BYTES: usize = 256 * 1024;

pub(crate) const MAX_TCI_INBOUND_FRAME_BYTES: usize = 256 * 1024;

// Tungstenite 0.29 zero-fills this scratch space before each read, including
// nonblocking reads that return WouldBlock. Avoid its 128 KiB default in our
// 2 ms polling loop. This is NOT a frame/message limit: larger inbound messages
// are still assembled up to the existing limits, and outgoing IQ is unchanged.
pub(crate) const TCI_READ_BUFFER_BYTES: usize = 8 * 1024;

pub(crate) const TX_CODEC_DECODE_ERROR_FORCE_RX_LIMIT: u64 = 10;

pub(crate) const TX_CODEC_DECODE_ERROR_WINDOW: Duration = Duration::from_secs(1);

/// How long a connection may take to deliver a complete upgrade request. A
/// connection holds one of the `MAX_TCI_CONNECTIONS` slots from accept until
/// `handle_client` returns, so this also bounds how long an idle or partial
/// connection can occupy a slot. Browsers and the local proxy send the whole
/// request in one write; this only has to cover TCP splitting it.
pub(crate) const TCI_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const TCI_HANDSHAKE_POLL: Duration = Duration::from_millis(2);

#[derive(Debug)]
pub(crate) enum AcceptError {
    Failed(WsError),
    TimedOut,
}

impl std::fmt::Display for AcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(error) => write!(f, "{error}"),
            Self::TimedOut => write!(f, "upgrade request incomplete at the handshake deadline"),
        }
    }
}

/// Performs the server side of the WebSocket upgrade on a nonblocking socket.
/// A request that arrives in several pieces interrupts the handshake with
/// `WouldBlock`; the retained handshake state is resumed until the request is
/// complete, the peer fails it, or `timeout` has passed.
pub(crate) fn accept_with_deadline<C: Callback>(
    stream: TcpStream,
    callback: C,
    config: WebSocketConfig,
    timeout: Duration,
) -> Result<WebSocket<TcpStream>, AcceptError> {
    let deadline = Instant::now() + timeout;
    let mut attempt = accept_hdr_with_config(stream, callback, Some(config));
    loop {
        match attempt {
            Ok(websocket) => return Ok(websocket),
            Err(HandshakeError::Failure(error)) => return Err(AcceptError::Failed(error)),
            Err(HandshakeError::Interrupted(pending)) => {
                if Instant::now() >= deadline {
                    return Err(AcceptError::TimedOut);
                }
                thread::sleep(TCI_HANDSHAKE_POLL);
                attempt = pending.handshake();
            }
        }
    }
}

/// Environment switch for TCP_NODELAY on accepted TCI sockets. The option is on
/// unless this is set to 0, false, off or no. It exists so a matched
/// comparison can use one binary for both arms.
pub(crate) const TCI_NODELAY_ENV: &str = "SATURN_BRIDGE_TCI_NODELAY";

/// Reads the TCP_NODELAY setting: `(enabled, warning)`. Unset or empty means
/// on. A value that is not recognized also means on, with a warning, so a typo
/// cannot silently switch the option off.
pub(crate) fn parse_nodelay_setting(value: Option<&str>) -> (bool, Option<String>) {
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return (true, None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => (false, None),
        "1" | "true" | "on" | "yes" => (true, None),
        _ => (
            true,
            Some(format!(
                "{TCI_NODELAY_ENV}={raw:?} is not recognized (use 0 or 1); TCP_NODELAY stays on"
            )),
        ),
    }
}

/// Whether accepted TCI sockets get TCP_NODELAY, decided once from the
/// environment and logged the first time it is asked (at start-up).
pub(crate) fn tci_nodelay_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let (enabled, warning) =
            parse_nodelay_setting(std::env::var(TCI_NODELAY_ENV).ok().as_deref());
        if let Some(warning) = warning {
            eprintln!("saturn-bridge: {warning}");
        }
        println!(
            "saturn-bridge: TCP_NODELAY on accepted TCI sockets: {}",
            if enabled { "on" } else { "off" }
        );
        enabled
    })
}

/// A socket whose TCP_NODELAY can be set; `TcpStream` in production.
pub(crate) trait NoDelaySocket {
    fn set_nodelay(&self, enabled: bool) -> io::Result<()>;
    /// The option as the kernel reports it for this socket (getsockopt), not as the caller last set it.
    fn nodelay(&self) -> io::Result<bool>;
}

impl NoDelaySocket for TcpStream {
    fn set_nodelay(&self, enabled: bool) -> io::Result<()> {
        TcpStream::set_nodelay(self, enabled)
    }

    fn nodelay(&self) -> io::Result<bool> {
        TcpStream::nodelay(self)
    }
}

/// What this Bridge can prove about TCP_NODELAY on the sockets it accepted, published in perf.json beside its PID and
/// build identity: how many sockets it set and then read back as on, and how many it could not. Totals since the Bridge
/// started. The evidence is the kernel's own answer for each accepted socket, so it is production evidence tied to the
/// serving process, not a log line from a test harness.
pub(crate) struct NodelayStats {
    confirmed: AtomicU64,
    failed: AtomicU64,
}

impl NodelayStats {
    pub(crate) const fn new() -> Self {
        Self {
            confirmed: AtomicU64::new(0),
            failed: AtomicU64::new(0),
        }
    }

    pub(crate) fn confirmed(&self) -> u64 {
        self.confirmed.load(Ordering::Relaxed)
    }

    pub(crate) fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

pub(crate) static NODELAY_STATS: NodelayStats = NodelayStats::new();

/// Sets TCP_NODELAY on an accepted client socket when `enabled`, and reports
/// whether it is now on. RX audio frames are small and leave every ~21 ms, so
/// without it a frame can wait behind the peer's delayed ACK. A socket that
/// refuses the option is logged and still served: this is a tuning option, not
/// a reason to drop a client. Whether it improves listening on a real link is
/// not established.
///
/// "On" means the kernel read it back as on. A set that succeeds but reads back off, or cannot be read back, counts as
/// a failure in `stats`, never as a confirmation. Nothing is counted when the setting is off.
pub(crate) fn apply_nodelay(
    socket: &impl NoDelaySocket,
    addr: SocketAddr,
    enabled: bool,
    stats: &NodelayStats,
) -> bool {
    if !enabled {
        return false;
    }
    match socket.set_nodelay(true) {
        Ok(()) => match socket.nodelay() {
            Ok(true) => {
                stats.confirmed.fetch_add(1, Ordering::Relaxed);
                true
            }
            Ok(false) => {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                eprintln!("saturn-bridge: TCI websocket from {addr}: TCP_NODELAY was set but reads back off, serving without it");
                false
            }
            Err(error) => {
                stats.failed.fetch_add(1, Ordering::Relaxed);
                eprintln!("saturn-bridge: TCI websocket from {addr}: could not read TCP_NODELAY back, not counting it as confirmed: {error}");
                false
            }
        },
        Err(error) => {
            stats.failed.fetch_add(1, Ordering::Relaxed);
            eprintln!(
                "saturn-bridge: TCI websocket from {addr}: could not set TCP_NODELAY, serving without it: {error}"
            );
            false
        }
    }
}

pub(crate) fn handle_client(
    stream: TcpStream,
    addr: SocketAddr,
    client_id: u64,
    command_tx: &impl TciCommandSink,
    clients: &ClientRegistry,
    operator_client_id: &Arc<AtomicU64>,
    operator_control_at: &Arc<Mutex<Option<Instant>>>,
    radio_model: &Arc<Mutex<RadioModel>>,
    drop_count: &Arc<AtomicU64>,
    full_rate_iq_stats: &Arc<FullRateIqTransportStats>,
    remote_tx_rf_enabled: bool,
    tx_codec_runtime_flags: TxCodecRuntimeFlags,
    satp_advertisement: (bool, u16),
    display: &DisplayTransport,
    #[cfg(feature = "offline-puresignal-owner-adapters")] shared_tx: &Arc<
        Mutex<Option<crate::tx_thread::ps_ingress::SharedIngress>>,
    >,
) {
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    let tx_codec_runtime_flags = shared_tx
        .lock_unpoisoned()
        .as_ref()
        .map(|s| TxCodecRuntimeFlags {
            opus_decode_enabled: s.managed_opus_available(),
        })
        .unwrap_or(tx_codec_runtime_flags);
    apply_nodelay(&stream, addr, tci_nodelay_enabled(), &NODELAY_STATS);
    // Without nonblocking mode the handshake could block with no deadline, so
    // a socket that cannot be switched is dropped rather than served.
    if let Err(error) = stream.set_nonblocking(true) {
        eprintln!(
            "saturn-bridge: TCI websocket from {addr} dropped: cannot set nonblocking: {error}"
        );
        return;
    }
    let mut connect_lane_hint = None;
    let accept_result = accept_with_deadline(
        stream,
        |request: &Request, response: Response| {
            connect_lane_hint = lane_hint_for_request_path(request.uri().path());
            Ok(response)
        },
        tci_websocket_config(),
        TCI_HANDSHAKE_TIMEOUT,
    );
    match accept_result {
        Ok(mut websocket) => {
            let outbound = ClientOutbound::new_with_transport_stats(
                Arc::clone(full_rate_iq_stats),
                Arc::clone(&display.spectrum_stats),
            );
            let operator_eligible = addr.ip().is_loopback();
            let (role, first_client, client_count) = register_client(
                clients,
                operator_client_id,
                client_id,
                outbound.clone(),
                tx_codec_runtime_flags,
                connect_lane_hint,
                operator_eligible,
            );
            if display.spectrum_supported {
                if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
                    client.state.display_spectrum_supported = true;
                }
            }
            println!(
                "saturn-bridge: TCI client {client_id} assigned {} role ({client_count} connected){}",
                role.as_tci(),
                match connect_lane_hint {
                    Some(SplitSocketKind::Control) => " [control path]",
                    Some(SplitSocketKind::Media) => " [media path]",
                    None => "",
                }
            );

            // A media-lane socket must never carry text; the paired control
            // socket receives the snapshot instead.
            if connect_lane_hint != Some(SplitSocketKind::Media) {
                let mut snapshot = initial_snapshot_messages(
                    &radio_model.lock_unpoisoned(),
                    remote_tx_rf_enabled,
                    client_id,
                    role,
                    satp_advertisement,
                );
                if display.spectrum_supported {
                    // Advertise before `ready;` so the browser knows whether it
                    // may withhold iq_start for display negotiation.
                    let ready_at = snapshot
                        .iter()
                        .position(|message| message == "ready;")
                        .unwrap_or(snapshot.len());
                    snapshot.insert(ready_at, DISPLAY_SPECTRUM_CAPS_MESSAGE.to_string());
                }
                #[cfg(feature = "offline-puresignal-owner-adapters")]
                if let Some(s) = shared_tx
                    .lock_unpoisoned()
                    .as_ref()
                    .filter(|s| s.remote_media_review())
                {
                    let ready_at = snapshot
                        .iter()
                        .position(|m| m == "ready;")
                        .unwrap_or(snapshot.len());
                    snapshot.insert(ready_at, s.remote_media_caps().into());
                    snapshot.insert(ready_at, s.ps_control_caps());
                    if let Some(caps) = s.auto_mode_caps() {
                        snapshot.insert(ready_at, caps.into());
                    }
                    snapshot.insert(ready_at, s.drive_limit_message());
                    snapshot.insert(
                        ready_at,
                        "saturn_ps_manual_attenuation_caps:0,rx-off-ordered-v1;".into(),
                    );
                    snapshot.insert(ready_at, s.arm_policy_message());
                    snapshot.insert(ready_at, "saturn_tx_fault_ack_caps:0,stop-fence-v1;".into());
                    snapshot.insert(
                        ready_at,
                        "saturn_ps_native_two_tone_caps:0,wdsp-postgen-two-tone-v1;".into(),
                    );
                    if let Some(caps) = s.two_tone_caps() {
                        snapshot.insert(ready_at, caps);
                    }
                    if let Some(owner) = s.owner_status_message() {
                        snapshot.insert(ready_at + 1, owner);
                    }
                    snapshot.insert(
                        ready_at + 1,
                        format!(
                            "saturn_ps_measurement_caps:0,{},{},rx-bypass,{},{},{},{};",
                            s.measurement_only_mode(),
                            s.measurement_duration_ms(),
                            env!("SATURN_BRIDGE_SOURCE_PIN"),
                            env!("SATURN_BRIDGE_WDSP_ARCHIVE_SHA256"),
                            s.measurement_frequency_hz(),
                            s.measurement_capture_mode()
                        ),
                    );
                    if s.measurement_only_mode() {
                        snapshot.insert(
                            ready_at + 1,
                            "saturn_ps_stimulus_caps:0,saturn-timing-multisine-v1;".into(),
                        );
                        snapshot.insert(
                            ready_at + 1,
                            format!(
                                "saturn_ps_measurement_mic_gain_db:0,{};",
                                crate::wdsp::ps_native::MEASUREMENT_MIC_GAIN_DB
                            ),
                        );
                    }
                }
                let drops = enqueue_initial_snapshot(&outbound, snapshot);
                drop_count.fetch_add(drops, Ordering::Relaxed);
            }
            outbound.mark_writer_started();

            if first_client {
                let _ = command_tx.send(TciCommand::ClientConnected);
            }

            let mut bulk_pause_until: Option<Instant> = None;
            let mut sender =
                BufferedSender::with_drop_counter(Arc::clone(&outbound), Arc::clone(drop_count));
            let mut previous_loop = Instant::now();
            let mut satp_status_at = Instant::now() - Duration::from_secs(1);
            loop {
                if connect_lane_hint != Some(SplitSocketKind::Media)
                    && satp_status_at.elapsed() >= Duration::from_millis(250)
                {
                    let message = radio_model
                        .lock_unpoisoned()
                        .satp
                        .message(client_id, Instant::now());
                    outbound.enqueue(OutboundMessage::Text(message));
                    satp_status_at = Instant::now();
                }
                let loop_started = Instant::now();
                sender.record_writer_loop_gap(loop_started.duration_since(previous_loop));
                previous_loop = loop_started;
                // Complete a partially written frame before accepting another
                // application message. Never re-send library-owned data.
                if sender.is_pending() {
                    match sender.flush(&mut websocket) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            eprintln!(
                                "saturn-bridge: TCI websocket flush error for {addr}: {error}"
                            );
                            break;
                        }
                    }
                }
                let mut client_closed = false;
                for _ in 0..64 {
                    match websocket.read() {
                        Ok(message) => {
                            #[cfg(feature = "offline-puresignal-owner-adapters")]
                            let shared = shared_tx.lock_unpoisoned().clone();
                            #[cfg(feature = "offline-puresignal-owner-adapters")]
                            let keep = handle_incoming_message_shared(
                                message,
                                command_tx,
                                clients,
                                operator_client_id,
                                operator_control_at,
                                client_id,
                                shared.as_ref(),
                            );
                            #[cfg(not(feature = "offline-puresignal-owner-adapters"))]
                            let keep = handle_incoming_message(
                                message,
                                command_tx,
                                clients,
                                operator_client_id,
                                operator_control_at,
                                client_id,
                            );
                            if !keep {
                                client_closed = true;
                                break;
                            }
                        }
                        Err(WsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                            break;
                        }
                        Err(WsError::ConnectionClosed) | Err(WsError::AlreadyClosed) => {
                            client_closed = true;
                            break;
                        }
                        Err(error) => {
                            eprintln!(
                                "saturn-bridge: TCI websocket read error from {addr}: {error}"
                            );
                            client_closed = true;
                            break;
                        }
                    }
                }
                if client_closed {
                    break;
                }

                while !sender.is_pending() {
                    let now = Instant::now();
                    if bulk_pause_until.map(|until| now >= until).unwrap_or(false) {
                        bulk_pause_until = None;
                    }

                    let tcp_outq_bytes = tcp_outq_bytes(websocket.get_ref()).unwrap_or(0);
                    outbound.record_tcp_outq_high_watermark(tcp_outq_bytes);
                    let tcp_outq_allows_bulk = bulk_allowed_for_tcp_outq(tcp_outq_bytes);
                    if !tcp_outq_allows_bulk {
                        outbound.record_send_blocked(Duration::from_millis(2));
                        bulk_pause_until =
                            Some(now + Duration::from_millis(BULK_BACKPRESSURE_PAUSE_MS));
                    }

                    let allow_bulk = bulk_pause_until.is_none() && tcp_outq_allows_bulk;
                    let Some(item) = outbound.next_message(allow_bulk) else {
                        break;
                    };
                    match sender.send(&mut websocket, item) {
                        Ok(true) => {
                            client_closed = true;
                            break;
                        }
                        Ok(false) if !sender.is_pending() => {}
                        Ok(false) => {
                            outbound.record_send_blocked(Duration::from_millis(2));
                            break;
                        }
                        Err(WsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                            outbound.record_send_blocked(Duration::from_millis(2));
                            bulk_pause_until = Some(
                                Instant::now() + Duration::from_millis(BULK_BACKPRESSURE_PAUSE_MS),
                            );
                            break;
                        }
                        Err(error) => {
                            eprintln!("saturn-bridge: TCI websocket send error to {addr}: {error}");
                            client_closed = true;
                            break;
                        }
                    }
                }
                if client_closed {
                    break;
                }

                match sender.flush(&mut websocket) {
                    Ok(true) => break,
                    Ok(false) => {
                        if bulk_pause_until
                            .map(|until| Instant::now() >= until)
                            .unwrap_or(false)
                        {
                            bulk_pause_until = None;
                        }
                    }
                    Err(error) => {
                        eprintln!("saturn-bridge: TCI websocket flush error for {addr}: {error}");
                        break;
                    }
                }

                thread::sleep(Duration::from_millis(2));
            }

            drop(sender);

            #[cfg(feature = "offline-puresignal-owner-adapters")]
            let shared_disconnect_selected = {
                let shared = shared_tx.lock_unpoisoned().clone();
                if let Some(shared) = &shared {
                    cancel_shared_disconnect(shared, clients, operator_client_id, client_id);
                }
                shared.is_some()
            };
            #[cfg(not(feature = "offline-puresignal-owner-adapters"))]
            let shared_disconnect_selected = false;

            let disconnect = unregister_client(clients, operator_client_id, client_id);
            if disconnect.was_operator {
                {
                    let mut model = radio_model.lock_unpoisoned();
                    model.satp.revoke_owner(client_id);
                    // Local analog audio belongs to the operator's session,
                    // not to any viewer promoted after it disconnects.
                    model.desired.tx_monitor_enabled = false;
                    model.desired.rx_headphones_enabled = false;
                }
                *operator_control_at.lock_unpoisoned() = None;
                if !shared_disconnect_selected {
                    let _ = command_tx.send(TciCommand::SetTxEnabled(false));
                }
            }
            if disconnect.split_media_loss_forces_rx {
                if !shared_disconnect_selected {
                    let _ = command_tx.send(TciCommand::SetTxEnabled(false));
                }
            }
            if let Some(peer_id) = disconnect.split_closed_peer {
                println!(
                    "saturn-bridge: closed split peer media client {peer_id} after control disconnect"
                );
            }
            if let Some(promoted_id) = disconnect.promoted_operator {
                send_role_to_client(
                    clients,
                    promoted_id,
                    TciClientRole::Operator,
                    &format!("saturn-bridge: TCI promoted client {promoted_id} to operator"),
                );
            }
            if disconnect.remaining_clients == 0 {
                let _ = command_tx.send(TciCommand::ClientDisconnected);
            }
            println!(
                "saturn-bridge: TCI client {client_id} disconnected from {addr} ({} connected)",
                disconnect.remaining_clients
            );
        }
        Err(error) => {
            eprintln!("saturn-bridge: TCI websocket accept failed from {addr}: {error}");
        }
    }
}

pub(crate) struct ClientDisconnect {
    pub(crate) was_operator: bool,
    pub(crate) split_media_loss_forces_rx: bool,
    pub(crate) split_closed_peer: Option<u64>,
    pub(crate) promoted_operator: Option<u64>,
    pub(crate) remaining_clients: usize,
}

pub(crate) fn register_client(
    clients: &ClientRegistry,
    operator_client_id: &Arc<AtomicU64>,
    client_id: u64,
    outbound: Arc<ClientOutbound>,
    tx_codec_runtime_flags: TxCodecRuntimeFlags,
    connect_lane_hint: Option<SplitSocketKind>,
    operator_eligible: bool,
) -> (TciClientRole, bool, usize) {
    let mut clients = clients.lock_unpoisoned();
    let first_client = clients.is_empty();
    let mut state = ClientState::with_tx_codec_runtime_flags(tx_codec_runtime_flags);
    state.connect_lane_hint = connect_lane_hint;
    state.operator_eligible = operator_eligible;
    outbound.set_client_id(client_id);
    clients.insert(client_id, ClientConnection { outbound, state });

    let current_operator = operator_client_id.load(Ordering::SeqCst);
    let role = if operator_eligible
        && (current_operator == 0 || !clients.contains_key(&current_operator))
    {
        operator_client_id.store(client_id, Ordering::SeqCst);
        TciClientRole::Operator
    } else {
        TciClientRole::Viewer
    };
    (role, first_client, clients.len())
}

pub(crate) fn unregister_client(
    clients: &ClientRegistry,
    operator_client_id: &Arc<AtomicU64>,
    client_id: u64,
) -> ClientDisconnect {
    let mut clients = clients.lock_unpoisoned();
    let current_operator = operator_client_id.load(Ordering::SeqCst);
    let split_media_loss_forces_rx =
        split_media_client_paired_with_operator_in_clients(&clients, current_operator, client_id);
    let split_closed_peer =
        queue_split_media_peer_close_for_control_in_clients(&clients, client_id);
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    if let Some(client) = clients.get(&client_id) {
        client
            .state
            .authorization_live
            .store(false, Ordering::SeqCst);
    }
    clients.remove(&client_id);

    let was_operator = current_operator == client_id;
    let mut promoted_operator = None;
    if was_operator {
        if let Some((&next_operator, _)) = clients.iter().find(|(_, client)| {
            client.state.operator_eligible
                && !client_is_split_media(client)
                && client.state.connect_lane_hint != Some(SplitSocketKind::Media)
                && client.state.split.as_ref().and_then(|split| split.role)
                    != Some(TciClientRole::Viewer)
        }) {
            operator_client_id.store(next_operator, Ordering::SeqCst);
            promoted_operator = Some(next_operator);
        } else {
            operator_client_id.store(0, Ordering::SeqCst);
        }
    }

    ClientDisconnect {
        was_operator,
        split_media_loss_forces_rx,
        split_closed_peer,
        promoted_operator,
        remaining_clients: clients.len(),
    }
}

pub(crate) fn send_role_to_client(
    clients: &ClientRegistry,
    client_id: u64,
    role: TciClientRole,
    log_message: &str,
) {
    if let Some(outbound) = clients
        .lock_unpoisoned()
        .get(&client_id)
        .map(|client| client.outbound.clone())
    {
        let _ = outbound.enqueue(OutboundMessage::SafetyText(remote_client_role_message(
            client_id, role,
        )));
        println!("{log_message}");
    }
}

/// Queue a new connection's initial snapshot, in order, and return how many queued messages were dropped.
///
/// The role announcement is queued as a SAFETY message, like every later role notice (a viewer session releasing the operator slot, a promotion, a move
/// to the control lane). Safety messages are written before ordinary text, so with the announcement queued as ordinary text a notice sent between the
/// snapshot being queued and its being written (a browser declares its viewer session the moment its socket opens, and on a busy host the connection thread
/// has not yet written anything) was written FIRST and the snapshot's older announcement AFTER it: the client was told `viewer` and then, from the stale
/// snapshot, `operator`, and kept the role the Bridge had already taken away (the 2026-10-14 managed-update validations on the G2). Within the safety
/// queue the notices keep the order in which they were made.
pub(crate) fn enqueue_initial_snapshot(outbound: &ClientOutbound, snapshot: Vec<String>) -> u64 {
    let mut dropped = 0;
    for message in snapshot {
        let queued = if message.starts_with("remote_client_role:") {
            OutboundMessage::SafetyText(message)
        } else {
            OutboundMessage::Text(message)
        };
        dropped += outbound.enqueue(queued);
    }
    dropped
}

pub(crate) fn initial_snapshot_messages(
    model: &RadioModel,
    remote_tx_rf_enabled: bool,
    client_id: u64,
    role: TciClientRole,
    satp_advertisement: (bool, u16),
) -> Vec<String> {
    vec![
        "protocol:SaturnBridge,2.0;".to_string(),
        "device:ANAN-G2;".to_string(),
        "receive_only:false;".to_string(),
        "trx_count:1;".to_string(),
        "channel_count:2;".to_string(),
        "vfo_limits:10000,61440000;".to_string(),
        format!(
            "if_limits:-{},{};",
            model.desired.ddc0_sample_rate_khz as u32 * 500,
            model.desired.ddc0_sample_rate_khz as u32 * 500
        ),
        "modulations_list:LSB,USB,CWL,CWU,AM,SAM,DSB,FM,NFM,DIGL,DIGU,WFM;".to_string(),
        "saturn_satp_supported:true;".to_string(),
        format!("saturn_satp_enabled:{};", satp_advertisement.0),
        "saturn_satp_version:2;".to_string(),
        format!("saturn_satp_tx_port:{};", satp_advertisement.1),
        "saturn_satp_tx_format:48000,float32_le,1,128;".to_string(),
        "saturn_satp_feedback:false;".to_string(),
        model.satp.message(client_id, Instant::now()),
        remote_client_role_message(client_id, role),
        format!("vfo:0,0,{};", model.desired.vfo_a_hz),
        format!("vfo:0,1,{};", model.desired.vfo_b_hz),
        format!(
            "vfo_active:0,{};",
            if model.desired.active_vfo == 0 {
                "A"
            } else {
                "B"
            }
        ),
        format!("split:0,{};", model.desired.split_enabled),
        format!("split_enable:0,{};", model.desired.split_enabled),
        format!("dds:0,{};", model.desired.iq_center_hz),
        format!("rx_adc:0,{};", model.desired.ddc0_adc),
        format!("rx_antenna:0,{};", model.desired.rx_antenna.max(1).min(3)),
        format!("rx_attenuation:0,{};", model.desired.rx_attenuation_db),
        format!(
            "iq_samplerate:{};",
            model.desired.ddc0_sample_rate_khz as u32 * 1000
        ),
        format!("modulation:0,{};", model.desired.mode),
        format!("rx_volume:0,0,{:.1};", model.desired.rx_volume_db),
        format!("rx_ssql:0,{};", model.desired.rx_ssql_enabled),
        format!(
            "rx_ssql_threshold:0,{:.0};",
            model.desired.rx_ssql_threshold
        ),
        format!(
            "rx_nr:0,{};",
            model.desired.rx_noise_reduction_mode != NoiseReductionMode::Off
        ),
        format!("rx_nr_mode:0,{};", model.desired.rx_noise_reduction_mode),
        format!(
            "rx_nr_level:0,{:.0};",
            model.desired.rx_noise_reduction_level
        ),
        format!("rx_nr2_gain_method:0,{};", model.desired.rx_nr2_gain_method),
        format!("rx_nr2_npe_method:0,{};", model.desired.rx_nr2_npe_method),
        format!(
            "rx_nr2_post_filter:0,{};",
            model.desired.rx_nr2_post_filter_enabled
        ),
        format!("rx_wbfm_supported:0,{};", crate::wdsp::wbfm_supported()),
        format!("rx_wbfm_deemphasis:0,{};", model.desired.rx_wbfm_deemphasis),
        format!(
            "rx_wbfm_stereo:0,{};",
            model.observed.rx_wbfm_stereo_detected
        ),
        format!(
            "rx_filter_band:0,{},{};",
            model.desired.filter_low_hz, model.desired.filter_high_hz
        ),
        format!("rx_nb:0,{};", model.desired.nb_mode),
        format!("rx_nb_threshold:0,{:.2};", model.desired.nb_threshold),
        format!("rx_anr_taps:0,{};", model.desired.rx_anr_taps),
        format!("rx_anr_delay:0,{};", model.desired.rx_anr_delay),
        format!("rx_anr_gain:0,{:.6};", model.desired.rx_anr_gain),
        format!("rx_anr_leakage:0,{:.6};", model.desired.rx_anr_leakage),
        format!("rx_anf:0,{};", model.desired.anf_enabled),
        format!("rx_anf_taps:0,{};", model.desired.rx_anf_taps),
        format!("rx_anf_delay:0,{};", model.desired.rx_anf_delay),
        format!("rx_anf_gain:0,{:.6};", model.desired.rx_anf_gain),
        format!("rx_anf_leakage:0,{:.6};", model.desired.rx_anf_leakage),
        format!("rx_agc:0,{};", model.desired.agc_mode),
        format!("rx_agc_gain:0,{:.0};", model.desired.agc_gain),
        format!(
            "agc_mode:0,{};",
            match model.desired.agc_mode {
                crate::radio_model::AgcMode::Off => "off",
                crate::radio_model::AgcMode::Fast => "fast",
                _ => "normal",
            }
        ),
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
        format!("tx_drive:0,{};", model.desired.tx_drive),
        format!("drive:0,{};", model.desired.tx_drive),
        format!("remote_tx_rf_enabled:0,{remote_tx_rf_enabled};"),
        format!("tx_enable:0,{remote_tx_rf_enabled};"),
        format!("tx_mic_gain:0,{:.1};", model.desired.tx_mic_gain_db),
        format!("trx:0,{};", model.desired.tx_enabled),
        format!(
            "tx_monitor_supported:0,{};tx_monitor:0,{};tx_monitor_level:0,{:.1};",
            model.desired.tx_monitor_available,
            model.desired.tx_monitor_enabled,
            model.desired.tx_monitor_level_db
        ),
        format!(
            "rx_headphones_supported:0,{};rx_headphones:0,{};",
            model.desired.rx_headphones_available, model.desired.rx_headphones_enabled
        ),
        format!("tx_frequency:{};", model.desired.tx_frequency_hz),
        format!("tx_state:0,{};", model.desired.tx_phase),
        format!(
            "tx_filter_band:0,{},{};",
            model.desired.tx_filter_low_hz, model.desired.tx_filter_high_hz
        ),
        format!("rx_eq_enable:0,{};", model.desired.rx_eq_enabled),
        format!("tx_eq_enable:0,{};", model.desired.tx_eq_enabled),
    ]
    .into_iter()
    // Operator restore needs the committed equipment profile before ready,
    // even if no tuning/state change follows this new connection.
    .chain(TciFrontend::pa_calibration_messages(model))
    .chain((1..=10).flat_map(|i| {
        vec![
            format!("rx_eq_band:0,{},{};", i, model.desired.rx_eq_bands[i]),
            format!("tx_eq_band:0,{},{};", i, model.desired.tx_eq_bands[i]),
        ]
    }))
    .chain([
        format!("tx_cfc_enable:0,{};", model.desired.cfc_enabled),
        format!("tx_cfc_precomp:0,{:.1};", model.desired.cfc_precomp_db),
    ])
    .chain(
        (0..10usize).map(|i| format!("tx_cfc_band:0,{},{:.1};", i + 1, model.desired.cfc_bands[i])),
    )
    .chain([
        format!(
            "tx_phase_rotator:0,{};",
            model.desired.tx_phase_rotator_enabled
        ),
        format!(
            "tx_phase_rotator_auto:0,{};",
            model.desired.tx_phase_rotator_auto
        ),
        format!(
            "tx_phase_rotator_corner:0,{:.0};",
            model.desired.tx_phase_rotator_corner_hz
        ),
        format!("tx_puresignal:0,{};", model.desired.pure_signal_enabled),
        format!(
            "tx_puresignal_auto_attenuate:0,{};",
            model.desired.pure_signal_auto_attenuate
        ),
        format!(
            "tx_puresignal_attenuation:0,{};",
            model.desired.pure_signal_attenuation_db
        ),
        format!(
            "tx_puresignal_state:0,{};",
            model.observed.pure_signal_state
        ),
        format!(
            "tx_puresignal_feedback:0,{};",
            model.observed.pure_signal_feedback_level
        ),
        format!(
            "tx_puresignal_calibration_count:0,{};",
            model.observed.pure_signal_calibration_count
        ),
        format!(
            "tx_puresignal_correcting:0,{};",
            model.observed.pure_signal_correcting
        ),
        format!(
            "tx_puresignal_max_tx:0,{:.4};",
            model.observed.pure_signal_max_tx
        ),
        format!(
            "tx_puresignal_feedback_packets:0,{};",
            model.observed.pure_signal_feedback_packets
        ),
        format!(
            "tx_puresignal_feedback_gaps:0,{};",
            model.observed.pure_signal_feedback_gaps
        ),
        format!("tx_two_tone:0,{};", model.desired.two_tone_enabled),
        format!(
            "tx_two_tone_freq1:0,{:.0};",
            model.desired.tx_two_tone_freq1_hz
        ),
        format!(
            "tx_two_tone_freq2:0,{:.0};",
            model.desired.tx_two_tone_freq2_hz
        ),
        format!(
            "tx_two_tone_level_db:0,{:.1};",
            model.desired.tx_two_tone_level_db
        ),
        format!(
            "tx_two_tone_invert_lsb:0,{};",
            model.desired.tx_two_tone_invert_lsb
        ),
        format!(
            "tx_two_tone_delay_ms:0,{};",
            model.desired.tx_two_tone_delay_ms
        ),
        format!("tx_noise_gate:0,{};", model.desired.tx_noise_gate_enabled),
        format!(
            "tx_noise_gate_threshold:0,{:.1};",
            model.desired.tx_noise_gate_threshold_db
        ),
        format!("tx_dexp:0,{};", model.desired.tx_dexp_enabled),
        format!(
            "tx_dexp_threshold:0,{:.1};",
            model.desired.tx_dexp_threshold_db
        ),
        format!(
            "tx_dexp_expansion:0,{:.1};",
            model.desired.tx_dexp_expansion_db
        ),
        format!(
            "tx_speech_processor:0,{};",
            model.desired.tx_speech_processor_enabled
        ),
        format!(
            "tx_speech_processor_gain:0,{:.1};",
            model.desired.tx_speech_processor_gain_db
        ),
        format!("tx_cessb:0,{};", model.desired.tx_cessb_enabled),
        format!("rx_fft_size:0,{};", model.desired.rx_fft_size),
        format!("rx_low_latency:0,{};", model.desired.rx_low_latency),
        format!("tx_fft_size:0,{};", model.desired.tx_fft_size),
        format!("tx_low_latency:0,{};", model.desired.tx_low_latency),
        "tune:0,false;".to_string(),
        "audio_samplerate:48000;".to_string(),
        "ready;".to_string(),
    ])
    .collect()
}

pub(crate) fn handle_incoming_message(
    message: Message,
    command_tx: &impl TciCommandSink,
    clients: &ClientRegistry,
    operator_client_id: &Arc<AtomicU64>,
    operator_control_at: &Arc<Mutex<Option<Instant>>>,
    client_id: u64,
) -> bool {
    handle_incoming_message_inner(
        message,
        command_tx,
        clients,
        operator_client_id,
        operator_control_at,
        client_id,
    )
}

#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) fn cancel_shared_disconnect(
    shared: &crate::tx_thread::ps_ingress::SharedIngress,
    clients: &ClientRegistry,
    operator: &Arc<AtomicU64>,
    client: u64,
) {
    let owner = operator.load(Ordering::SeqCst);
    if owner == client
        || split_media_client_paired_with_operator_in_clients(
            &clients.lock_unpoisoned(),
            owner,
            client,
        )
    {
        shared.release();
        shared.freedv_disconnect(owner);
    }
    shared.sstv_disconnect(client);
}

#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) fn handle_incoming_message_shared(
    message: Message,
    legacy: &impl TciCommandSink,
    clients: &ClientRegistry,
    operator: &Arc<AtomicU64>,
    control_at: &Arc<Mutex<Option<Instant>>>,
    client: u64,
    shared: Option<&crate::tx_thread::ps_ingress::SharedIngress>,
) -> bool {
    let Some(shared) = shared else {
        return handle_incoming_message_inner(
            message, legacy, clients, operator, control_at, client,
        );
    };
    // Capture once, BEFORE role parsing, decoder work or any mailbox enqueue.
    let received_at = Instant::now();
    let capture = shared.capture(received_at);
    if let Message::Text(ref text) = message {
        if shared.fault_ack_message(client, text.as_ref(), capture.as_ref())
            || shared.measurement_message(client, text.as_ref(), capture.as_ref())
            || shared.two_tone_message(client, text.as_ref(), capture.as_ref())
            || shared.sstv_message(client, text.as_ref(), capture.as_ref())
            || shared.freedv_message(client, text.as_ref(), capture.as_ref())
        {
            return true;
        }
    }
    if shared.remote_media_review() {
        let owner = operator.load(Ordering::SeqCst);
        let (authorized, permitted_lane, codec) = {
            let registry = clients.lock_unpoisoned();
            let live = |id| {
                registry
                    .get(&id)
                    .is_some_and(|c| c.state.authorization_live.load(Ordering::SeqCst))
            };
            let paired =
                split_media_client_paired_with_operator_in_clients(&registry, owner, client);
            let permitted = split_session_pair_for_client_in_clients(&registry, owner)
                .map_or(owner == client, |p| p.media_client_id == client);
            (
                owner != 0 && live(owner) && live(client) && (owner == client || paired),
                permitted,
                // Control owner is authoritative. Codec negotiation may
                // precede the other lane's handshake; legacy mirrored decoder
                // state is not this review path's decoder/permission source.
                registry.get(&owner).map(|c| c.state.tx_codec_active),
            )
        };
        if let Message::Binary(ref bytes) = message {
            if !authorized {
                return true;
            }
            let result = if capture
                .as_ref()
                .is_none_or(|c| !shared.remote_frame_current(c, bytes))
            {
                Err(saturn_bridge::puresignal::Fault::GenerationMismatch)
            } else if !permitted_lane {
                Err(saturn_bridge::puresignal::Fault::WrongRoute)
            } else if parse_tci_mic_frame_parts(bytes).is_ok_and(|p| Some(p.codec) != codec) {
                Err(saturn_bridge::puresignal::Fault::WrongFormat)
            } else {
                capture
                    .as_ref()
                    .ok_or(saturn_bridge::puresignal::Fault::GenerationMismatch)
                    .and_then(|c| shared.remote_mic(c, client, bytes))
            };
            if let Err(fault) = result {
                if fault != saturn_bridge::puresignal::Fault::GenerationMismatch {
                    eprintln!(
                        "PSG1 media rejected client={client} selected={codec:?} fault={fault:?}"
                    );
                }
                if fault != saturn_bridge::puresignal::Fault::GenerationMismatch
                    && shared.selected_active(crate::tx_audio::TxAudioSource::Tci)
                {
                    if let Some(c) = &capture {
                        shared.stop_remote(c, fault);
                    }
                }
                send_safety_text_to_client_or_control(
                    clients,
                    client,
                    format!("tx_fault:0,psg1,{fault:?};"),
                );
            }
            return true; // neither legacy decoder nor legacy mic mailbox runs
        }
        if let Message::Text(ref text) = message {
            if authorized
                && shared.selected_active(crate::tx_audio::TxAudioSource::Tci)
                && text.split(';').any(|c| {
                    let name = c
                        .trim()
                        .split(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    matches!(
                        name.as_str(),
                        "session_open" | "session_lane" | "tx_codec" | "tx_codec_caps"
                    )
                })
            {
                shared.stop(saturn_bridge::puresignal::Fault::WrongRoute);
            }
        }
    }
    if matches!(message, Message::Close(_)) {
        cancel_shared_disconnect(shared, clients, operator, client);
    }
    if !shared.remote_media_review() {
        if let Message::Binary(ref bytes) = message {
            let owner = operator.load(Ordering::SeqCst);
            if owner != client
                && split_media_client_can_supply_mic(clients, owner, client, received_at)
            {
                // Separate TCP lanes have no ordered arm/media generation barrier
                // in the existing wire format. Do not relabel delayed old media.
                if shared.selected_active(crate::tx_audio::TxAudioSource::Tci) {
                    shared.stop(saturn_bridge::puresignal::Fault::WrongRoute);
                }
                send_safety_text_to_client_or_control(
                    clients,
                    client,
                    "tx_fault:0,shared_split_media_unqualified;".into(),
                );
                return true;
            }
            if owner == client
                || split_media_client_can_supply_mic(clients, owner, client, received_at)
            {
                if parse_tci_mic_frame_parts(bytes).is_ok_and(|p| p.codec != TxMicCodec::Pcm) {
                    if shared.selected_active(crate::tx_audio::TxAudioSource::Tci) {
                        shared.stop(saturn_bridge::puresignal::Fault::WrongFormat);
                    }
                    send_safety_text_to_client_or_control(
                        clients,
                        client,
                        "tx_fault:0,shared_opus_unqualified;".into(),
                    );
                    return true;
                }
            }
        }
    }
    struct Sink<'a, S> {
        shared: &'a crate::tx_thread::ps_ingress::SharedIngress,
        capture: Option<crate::tx_thread::ps_ingress::Capture>,
        legacy: &'a S,
        client: u64,
        configs: std::cell::RefCell<Vec<TciCommand>>,
        clients: &'a ClientRegistry,
    }
    impl<S: TciCommandSink> TciCommandSink for Sink<'_, S> {
        fn send(&self, command: TciCommand) -> Result<(), std::sync::mpsc::SendError<TciCommand>> {
            let command = if let TciCommand::HardwarePttArm(permit) = command {
                if !permit.live()
                    || self
                        .capture
                        .as_ref()
                        .is_none_or(|c| permit.context != Some(c.hardware_ptt_context()))
                {
                    permit.cancel();
                    send_safety_text_to_client_or_control(
                        self.clients,
                        self.client,
                        format!("saturn_ptt_rejected:0,{},Expired;", permit.id),
                    );
                    return Ok(());
                }
                TciCommand::HardwarePttArm(permit)
            } else {
                command
            };
            if crate::tx_thread::ps_ingress::is_tx_configuration(&command) {
                let mut configs = self.configs.borrow_mut();
                if configs.len() == 64 {
                    self.shared
                        .stop(saturn_bridge::puresignal::Fault::QueueOverrun);
                    // Rejection is reported for the entire retained batch at
                    // message end, after cancellation invalidated its epoch.
                    return Err(std::sync::mpsc::SendError(command));
                }
                configs.push(command);
                return Ok(());
            }
            if matches!(
                command,
                TciCommand::SetTxEnabled(true) | TciCommand::HardwarePttArm(_)
            ) && !self.configs.borrow().is_empty()
            {
                let batch = self.configs.take();
                if self
                    .shared
                    .configure_batch(self.client, self.capture.as_ref(), &batch)
                    .is_err()
                {
                    return Err(std::sync::mpsc::SendError(command));
                }
            }
            match self
                .shared
                .tci(self.client, self.capture.as_ref(), &command)
            {
                Ok(true) => Ok(()),
                Ok(false) => self.legacy.send(command),
                Err(fault) => {
                    if let TciCommand::HardwarePttArm(permit) = &command {
                        permit.cancel();
                        send_safety_text_to_client_or_control(
                            self.clients,
                            self.client,
                            format!("saturn_ptt_rejected:0,{},Rejected{fault:?};", permit.id),
                        );
                    } else if !matches!(command, TciCommand::MicAudioFrame(_)) {
                        send_safety_text_to_client_or_control(
                            self.clients,
                            self.client,
                            format!("tx_fault:0,shared_ingress,{fault:?};"),
                        );
                    }
                    Err(std::sync::mpsc::SendError(command))
                }
            }
        }
    }
    let sink = Sink {
        shared,
        capture,
        legacy,
        client,
        configs: std::cell::RefCell::new(Vec::new()),
        clients,
    };
    let keep = handle_incoming_message_inner(message, &sink, clients, operator, control_at, client);
    if let Err(fault) = shared.configure_batch(client, sink.capture.as_ref(), &sink.configs.take())
    {
        send_safety_text_to_client_or_control(
            clients,
            client,
            format!("tx_fault:0,shared_config,{fault:?};"),
        );
    }
    keep
}

fn handle_incoming_message_inner(
    message: Message,
    command_tx: &impl TciCommandSink,
    clients: &ClientRegistry,
    operator_client_id: &Arc<AtomicU64>,
    operator_control_at: &Arc<Mutex<Option<Instant>>>,
    client_id: u64,
) -> bool {
    let current_operator_client_id = operator_client_id.load(Ordering::SeqCst);
    let is_operator = current_operator_client_id == client_id;
    match message {
        Message::Text(text) => {
            let received_at = Instant::now();
            for command in text
                .split(';')
                .map(str::trim)
                .filter(|part| !part.is_empty())
            {
                if super::rx_capture::handle_command(command, clients, client_id, received_at) {
                    continue;
                }
                if let Some(args) = command.strip_prefix("saturn_ptt:") {
                    if let Some(value) = args.strip_prefix("0,stop,") {
                        let id = value.parse::<u64>().ok();
                        let permit = clients
                            .lock_unpoisoned()
                            .get(&client_id)
                            .and_then(|c| c.state.hardware_ptt.clone());
                        if operator_client_id.load(Ordering::SeqCst) == client_id
                            && permit
                                .as_ref()
                                .is_some_and(|p| Some(p.id) == id && p.cancel())
                        {
                            let _ = command_tx.send(TciCommand::SetTxEnabled(false));
                        }
                        continue;
                    }
                    let token = args.strip_prefix("0,").and_then(|v| v.parse::<u64>().ok());
                    let permit = clients
                        .lock_unpoisoned()
                        .get(&client_id)
                        .and_then(|c| c.state.hardware_ptt.clone());
                    if operator_client_id.load(Ordering::SeqCst) == client_id
                        && permit
                            .as_ref()
                            .is_some_and(|p| Some(p.id) == token && p.live())
                    {
                        if let Some(permit) = permit.filter(|p| p.claim()) {
                            eprintln!("saturn-bridge: rear PTT browser acknowledgment press_id={} round_trip_us={} physical_rf=unverified", permit.id, permit.observed_at.elapsed().as_micros());
                            reset_client_tx_uplink_attempt(clients, client_id);
                            let _ = command_tx.send(TciCommand::HardwarePttArm(permit));
                        }
                    } else {
                        send_text_to_client(
                            clients,
                            client_id,
                            format!(
                                "saturn_ptt_rejected:0,{},ReleasedOrNotOperator;",
                                token.unwrap_or(0)
                            ),
                        );
                    }
                    continue;
                }
                let manual_trx = command.split_once(':').is_some_and(|(name, args)| {
                    let args: Vec<_> = args.split(',').map(str::trim).collect();
                    name.eq_ignore_ascii_case("trx")
                        && !standard_tci_read_request(&name.to_ascii_lowercase(), &args)
                        && args
                            .get(if args.len() >= 2 { 1 } else { 0 })
                            .is_some_and(|v| parse_tci_bool(v).is_some())
                });
                if manual_trx && operator_client_id.load(Ordering::SeqCst) == client_id {
                    if let Some(permit) = clients
                        .lock_unpoisoned()
                        .get(&client_id)
                        .and_then(|c| c.state.hardware_ptt.as_ref())
                    {
                        permit.cancel();
                    }
                }
                parse_tci_command_with_roles(
                    command,
                    command_tx,
                    clients,
                    client_id,
                    operator_client_id.load(Ordering::SeqCst) == client_id,
                    Some(operator_client_id),
                );
            }
            if operator_client_id.load(Ordering::SeqCst) == client_id {
                *operator_control_at.lock_unpoisoned() = Some(received_at);
            }
            true
        }
        Message::Binary(data) => {
            if is_operator
                || split_media_client_can_supply_mic(
                    clients,
                    current_operator_client_id,
                    client_id,
                    Instant::now(),
                )
            {
                match parse_tci_mic_frame_result_for_client(clients, client_id, &data) {
                    Ok(frame) => {
                        if tx_codec_frame_is_stale(frame.received_at, Instant::now()) {
                            record_client_tx_codec_stale_drop(clients, client_id);
                            return true;
                        }
                        record_client_tx_mic_frame(
                            clients,
                            client_id,
                            frame.sequence,
                            frame.received_at,
                        );
                        let _ = command_tx.send(TciCommand::MicAudioFrame(frame));
                    }
                    Err(TciMicFrameParseError::NotMicFrame) => {}
                    Err(error) => {
                        let incoming_codec = parse_tci_mic_frame_parts(&data)
                            .ok()
                            .map(|parts| parts.codec);
                        eprintln!(
                            "saturn-bridge: TCI client {client_id} TX mic decode error: {error:?} incoming_codec={incoming_codec:?}"
                        );
                        match recover_client_tx_codec_to_pcm(clients, client_id, incoming_codec) {
                            TxCodecDecodeRecovery::FallbackToPcm => {
                                println!(
                                    "saturn-bridge: TCI client {client_id} TX codec fell back to PCM after Opus decode error"
                                );
                                send_safety_text_to_client_or_control(
                                    clients,
                                    client_id,
                                    tx_codec_accept_message(TxMicCodec::Pcm),
                                );
                                return true;
                            }
                            TxCodecDecodeRecovery::IgnorePendingOpus => return true,
                            TxCodecDecodeRecovery::None => {}
                        }
                        let action = record_client_tx_codec_decode_error(clients, client_id);
                        if action.force_rx {
                            send_safety_text_to_client_or_control(
                                clients,
                                client_id,
                                tx_codec_decode_fault_message(action.count, action.limit),
                            );
                            let _ = command_tx.send(TciCommand::SetTxEnabled(false));
                        }
                    }
                }
            }
            true
        }
        Message::Ping(payload) => {
            let _ = command_tx.send(TciCommand::RequestSmeter);
            let _ = payload;
            true
        }
        Message::Close(_) => false,
        _ => true,
    }
}

pub(crate) fn set_client_iq_stream_enabled(
    clients: &ClientRegistry,
    client_id: u64,
    enabled: bool,
) -> bool {
    let mut clients = clients.lock_unpoisoned();
    if let Some(client) = clients.get_mut(&client_id) {
        client.state.iq_stream_enabled = enabled;
    }
    // Mirror to the paired media client so binary IQ frames have
    // a destination on the media lane. client_wants_outbound_message then
    // routes RX IQ to the media client only.
    if let Some(media_id) = split_paired_media_client_id(&clients, client_id) {
        if let Some(media) = clients.get_mut(&media_id) {
            media.state.iq_stream_enabled = enabled;
        }
    }
    clients
        .values()
        .any(|client| client.state.iq_stream_enabled)
}

/// Apply a `saturn_display:` request and return the effective mode, which is
/// always `RawIq` on backends without spectrum support. Mirrored to the
/// paired media client, which is where display rows are delivered.
pub(crate) fn set_client_display_mode(
    clients: &ClientRegistry,
    client_id: u64,
    requested: DisplayMode,
) -> DisplayMode {
    let mut clients = clients.lock_unpoisoned();
    let Some(client) = clients.get_mut(&client_id) else {
        return DisplayMode::RawIq;
    };
    let effective = if client.state.display_spectrum_supported {
        requested
    } else {
        DisplayMode::RawIq
    };
    client.state.display_mode = effective;
    if let Some(media_id) = split_paired_media_client_id(&clients, client_id) {
        if let Some(media) = clients.get_mut(&media_id) {
            media.state.display_mode = effective;
        }
    }
    effective
}

/// Route a display ack to the socket that actually carries the rows: the
/// paired media client for split sessions, otherwise the sender itself.
pub(crate) fn record_client_display_ack(clients: &ClientRegistry, client_id: u64, sequence: u32) {
    let clients = clients.lock_unpoisoned();
    let target = split_paired_media_client_id(&clients, client_id).unwrap_or(client_id);
    if let Some(client) = clients.get(&target) {
        client.outbound.record_spectrum_ack(sequence);
    }
}

pub(crate) fn set_client_audio_stream_enabled(
    clients: &ClientRegistry,
    client_id: u64,
    enabled: bool,
) -> bool {
    let mut clients = clients.lock_unpoisoned();
    if let Some(client) = clients.get_mut(&client_id) {
        if client.state.audio_stream_enabled != enabled {
            client.outbound.advance_audio_capture_generation();
        }
        client.state.audio_stream_enabled = enabled;
    }
    // Mirror to the paired media client.
    if let Some(media_id) = split_paired_media_client_id(&clients, client_id) {
        if let Some(media) = clients.get_mut(&media_id) {
            if media.state.audio_stream_enabled != enabled {
                media.outbound.advance_audio_capture_generation();
            }
            media.state.audio_stream_enabled = enabled;
        }
    }
    clients
        .values()
        .any(|client| client.state.audio_stream_enabled)
}

pub(crate) fn set_client_audio_sample_rate(
    clients: &ClientRegistry,
    client_id: u64,
    sample_rate_hz: u32,
) {
    let mut clients = clients.lock_unpoisoned();
    if let Some(client) = clients.get_mut(&client_id) {
        client.state.audio_sample_rate_hz = sample_rate_hz;
    }
    if let Some(media_id) = split_paired_media_client_id(&clients, client_id) {
        if let Some(media) = clients.get_mut(&media_id) {
            media.state.audio_sample_rate_hz = sample_rate_hz;
        }
    }
}

pub(crate) fn set_client_audio_frame_float_count(
    clients: &ClientRegistry,
    client_id: u64,
    sample_count: u32,
) {
    let mut clients = clients.lock_unpoisoned();
    if let Some(client) = clients.get_mut(&client_id) {
        client.state.audio_frame_float_count = sample_count;
    }
    if let Some(media_id) = split_paired_media_client_id(&clients, client_id) {
        if let Some(media) = clients.get_mut(&media_id) {
            media.state.audio_frame_float_count = sample_count;
        }
    }
}

pub(crate) fn set_client_audio_channels(clients: &ClientRegistry, client_id: u64, channels: u32) {
    let mut clients = clients.lock_unpoisoned();
    let media_id = split_paired_media_client_id(&clients, client_id);
    if let Some(client) = clients.get_mut(&client_id) {
        client.state.audio_channels = channels;
    }
    if let Some(media_id) = media_id {
        if let Some(media) = clients.get_mut(&media_id) {
            media.state.audio_channels = channels;
        }
    }
    // A channel change can switch between shared mono and stereo encoders.
    let mut fell_back = false;
    for id in [Some(client_id), media_id].into_iter().flatten() {
        if let Some(client) = clients.get_mut(&id) {
            if client.state.rx_audio_codec == RxAudioCodec::Opus
                && !RxOpusTransport::global().available(channels.clamp(1, 2))
            {
                client.outbound.clear_audio();
                client.state.rx_audio_codec = RxAudioCodec::Pcm;
                fell_back = true;
            }
        }
    }
    if fell_back {
        let control_id = split_session_pair_for_client_in_clients(&clients, client_id)
            .map(|pair| pair.control_client_id)
            .unwrap_or(client_id);
        if let Some(control) = clients.get(&control_id) {
            control
                .outbound
                .enqueue(OutboundMessage::Text("audio_codec:pcm;".into()));
        }
    }
}

pub(crate) fn set_client_rx_audio_gain(
    clients: &ClientRegistry,
    client_id: u64,
    gain: RxAudioGain,
) -> RxAudioGain {
    let mut clients = clients.lock_unpoisoned();
    let media_id = split_paired_media_client_id(&clients, client_id);
    for id in [Some(client_id), media_id].into_iter().flatten() {
        if let Some(client) = clients.get_mut(&id) {
            if client.state.rx_audio_gain != gain {
                client.outbound.clear_audio();
            }
            client.state.rx_audio_gain = gain;
            if gain == RxAudioGain::Bridge {
                client.state.rx_audio_codec = RxAudioCodec::Pcm;
            }
        }
    }
    gain
}

pub(crate) fn set_client_rx_audio_codec(
    clients: &ClientRegistry,
    client_id: u64,
    requested: RxAudioCodec,
) -> RxAudioCodec {
    let mut clients = clients.lock_unpoisoned();
    let media_id = split_paired_media_client_id(&clients, client_id);
    let eligible = requested == RxAudioCodec::Opus
        && clients
            .get(&client_id)
            .map(|client| client.state.rx_audio_gain == RxAudioGain::Client)
            .unwrap_or(false)
        && clients
            .get(&client_id)
            .map(|client| {
                RxOpusTransport::global().available(client.state.audio_channels.clamp(1, 2))
            })
            .unwrap_or(false);
    let selected = if eligible {
        RxAudioCodec::Opus
    } else {
        RxAudioCodec::Pcm
    };
    for id in [Some(client_id), media_id].into_iter().flatten() {
        if let Some(client) = clients.get_mut(&id) {
            if client.state.rx_audio_codec != selected {
                client.outbound.clear_audio();
            }
            client.state.rx_audio_codec = selected;
        }
    }
    selected
}

pub(crate) fn set_client_audio_seq_gap_count(clients: &ClientRegistry, client_id: u64, gaps: u64) {
    if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
        client.state.audio_seq_gap_count = gaps;
    }
}

pub(crate) fn set_client_tx_uplink_stats(
    clients: &ClientRegistry,
    client_id: u64,
    degraded: bool,
    last_seq: u32,
    dropped_count: u64,
    buffered_bytes: u64,
    high_watermark_bytes: u64,
) {
    if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
        client.state.tx_uplink_degraded = degraded;
        client.state.tx_mic_browser_last_seq = last_seq;
        client.state.tx_mic_browser_dropped_count = dropped_count;
        client.state.tx_uplink_buffered_bytes = buffered_bytes;
        client.state.tx_uplink_buffered_high_watermark_bytes =
            high_watermark_bytes.max(buffered_bytes);
    }
}

pub(crate) fn reset_client_tx_codec_state(
    client: &mut ClientConnection,
    caps: BTreeSet<TxMicCodec>,
    selected: Option<TxMicCodec>,
    now: Instant,
) {
    client.state.tx_codec_caps = caps;
    client.state.tx_codec_decode_error_window_started_at = None;
    client.state.tx_codec_decode_error_window_count = 0;
    if let Some(codec) = selected {
        client.state.tx_codec_active = codec;
        client.state.tx_codec_negotiated_at = Some(now);
        client.state.tx_codec_decoder = Arc::new(Mutex::new(TxCodecDecoder::new_with_flags(
            codec,
            client.state.tx_codec_runtime_flags,
        )));
        client.state.tx_codec_degraded = false;
    } else {
        client.state.tx_codec_negotiated_at = None;
    }
}

pub(crate) fn set_client_tx_codec_caps(
    clients: &ClientRegistry,
    client_id: u64,
    caps: BTreeSet<TxMicCodec>,
) -> Option<TxMicCodec> {
    let mut clients = clients.lock_unpoisoned();
    let flags = clients
        .get(&client_id)
        .map(|client| client.state.tx_codec_runtime_flags)
        .unwrap_or_default();
    let selected = select_tx_codec(&caps, flags);
    let now = Instant::now();
    if let Some(client) = clients.get_mut(&client_id) {
        reset_client_tx_codec_state(client, caps.clone(), selected, now);
    }
    // Codec negotiation happens on the control lane, but TX mic
    // binary frames arrive on the paired media lane. Mirror the accepted state
    // so the media client owns the decoder that will actually consume frames.
    if let Some(media_id) = split_paired_media_client_id(&clients, client_id) {
        if let Some(media) = clients.get_mut(&media_id) {
            reset_client_tx_codec_state(media, caps, selected, now);
        }
    }
    selected
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxCodecDecodeRecovery {
    None,
    FallbackToPcm,
    IgnorePendingOpus,
}

/// Recover an Opus uplink without aborting an armed TX attempt.  Split control
/// and media lanes are independent TCP streams, and a corrupted or reordered
/// first Opus packet must not turn into ten decode errors and a forced RX.
/// When PCM was advertised, atomically downgrade both paired lanes and tell the
/// browser to continue with PCM.  Already queued Opus chunks are ignored until
/// the browser observes the acceptance message.
pub(crate) fn recover_client_tx_codec_to_pcm(
    clients: &ClientRegistry,
    client_id: u64,
    incoming_codec: Option<TxMicCodec>,
) -> TxCodecDecodeRecovery {
    if !matches!(
        incoming_codec,
        Some(TxMicCodec::OpusNb | TxMicCodec::OpusWb)
    ) {
        return TxCodecDecodeRecovery::None;
    }

    let mut clients = clients.lock_unpoisoned();
    let Some(client) = clients.get(&client_id) else {
        return TxCodecDecodeRecovery::None;
    };
    if client.state.tx_codec_active == TxMicCodec::Pcm {
        // Before the control lane's capability command is applied, the media
        // lane still owns its safe default PCM decoder.  Drop an early Opus
        // chunk and let negotiation catch up instead of counting a split-lane
        // ordering race as a codec failure.  The same rule drains chunks that
        // WebCodecs had already queued before a PCM fallback.
        if client.state.tx_codec_negotiated_at.is_none() || client.state.tx_codec_degraded {
            return TxCodecDecodeRecovery::IgnorePendingOpus;
        }
        return TxCodecDecodeRecovery::None;
    }
    if !client.state.tx_codec_caps.contains(&TxMicCodec::Pcm) {
        return TxCodecDecodeRecovery::None;
    }

    let mut affected = vec![client_id];
    if let Some(metadata) = client.state.split.as_ref() {
        if let Some(pair) = split_session_pair_in_clients(&clients, &metadata.session_id) {
            let paired_id = if pair.control_client_id == client_id {
                pair.media_client_id
            } else {
                pair.control_client_id
            };
            if paired_id != client_id {
                affected.push(paired_id);
            }
        }
    }

    let now = Instant::now();
    for affected_id in affected {
        if let Some(affected_client) = clients.get_mut(&affected_id) {
            let caps = affected_client.state.tx_codec_caps.clone();
            reset_client_tx_codec_state(affected_client, caps, Some(TxMicCodec::Pcm), now);
            affected_client.state.tx_codec_degraded = true;
        }
    }
    TxCodecDecodeRecovery::FallbackToPcm
}

pub(crate) fn send_text_to_client(clients: &ClientRegistry, client_id: u64, text: String) {
    if let Some(outbound) = clients
        .lock()
        .unwrap()
        .get(&client_id)
        .map(|client| client.outbound.clone())
    {
        let _ = outbound.enqueue(OutboundMessage::Text(text));
    }
}

pub(crate) fn send_safety_text_to_client_or_control(
    clients: &ClientRegistry,
    client_id: u64,
    text: String,
) {
    let outbound = {
        let clients = clients.lock_unpoisoned();
        let target_client_id = clients
            .get(&client_id)
            .and_then(|client| client.state.split.as_ref())
            .filter(|metadata| metadata.lane == Some(SplitSocketKind::Media))
            .and_then(|metadata| {
                split_session_pair_in_clients(&clients, &metadata.session_id)
                    .map(|pair| pair.control_client_id)
            })
            .unwrap_or(client_id);
        clients
            .get(&target_client_id)
            .map(|client| client.outbound.clone())
    };
    if let Some(outbound) = outbound {
        let _ = outbound.enqueue(OutboundMessage::SafetyText(text));
    }
}

pub(crate) fn reset_client_tx_uplink_attempt(clients: &ClientRegistry, client_id: u64) {
    if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
        client.state.tx_uplink_degraded = false;
        client.state.tx_mic_browser_last_seq = 0;
        client.state.tx_mic_browser_dropped_count = 0;
        client.state.tx_uplink_buffered_bytes = 0;
        client.state.tx_uplink_buffered_high_watermark_bytes = 0;
        client.state.tx_mic_last_arrived_seq = 0;
        client.state.tx_mic_seq_gap_count = 0;
        client.state.tx_mic_last_arrived_at = None;
        client.state.tx_codec_decode_error_window_started_at = None;
        client.state.tx_codec_decode_error_window_count = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TxCodecDecodeFaultAction {
    pub(crate) force_rx: bool,
    pub(crate) count: u64,
    pub(crate) limit: u64,
}

pub(crate) fn record_client_tx_codec_decode_error(
    clients: &ClientRegistry,
    client_id: u64,
) -> TxCodecDecodeFaultAction {
    record_client_tx_codec_decode_error_at(clients, client_id, Instant::now())
}

pub(crate) fn record_client_tx_codec_decode_error_at(
    clients: &ClientRegistry,
    client_id: u64,
    now: Instant,
) -> TxCodecDecodeFaultAction {
    let limit = TX_CODEC_DECODE_ERROR_FORCE_RX_LIMIT;
    let mut count = 0;
    let mut force_rx = false;
    if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
        client.state.tx_codec_decode_error_count =
            client.state.tx_codec_decode_error_count.saturating_add(1);
        let reset_window = client
            .state
            .tx_codec_decode_error_window_started_at
            .map(|started_at| {
                now.saturating_duration_since(started_at) > TX_CODEC_DECODE_ERROR_WINDOW
            })
            .unwrap_or(true);
        if reset_window {
            client.state.tx_codec_decode_error_window_started_at = Some(now);
            client.state.tx_codec_decode_error_window_count = 0;
        }
        client.state.tx_codec_decode_error_window_count = client
            .state
            .tx_codec_decode_error_window_count
            .saturating_add(1);
        count = client.state.tx_codec_decode_error_window_count;
        if count >= limit && !client.state.tx_codec_degraded {
            client.state.tx_codec_degraded = true;
            force_rx = true;
        }
    }
    TxCodecDecodeFaultAction {
        force_rx,
        count,
        limit,
    }
}

pub(crate) fn record_client_tx_codec_stale_drop(clients: &ClientRegistry, client_id: u64) {
    if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
        client.state.tx_codec_stale_drop_count =
            client.state.tx_codec_stale_drop_count.saturating_add(1);
    }
}

pub(crate) fn flush_client_tx_codec_decode_queue(
    clients: &ClientRegistry,
    operator_client_id: u64,
) -> bool {
    if operator_client_id == 0 {
        return false;
    }
    let mut clients = clients.lock_unpoisoned();
    let Some(operator) = clients.get_mut(&operator_client_id) else {
        return false;
    };
    operator.state.tx_codec_release_flush_count = operator
        .state
        .tx_codec_release_flush_count
        .saturating_add(1);
    true
}

pub(crate) fn next_wrapped_sequence(sequence: u32) -> u32 {
    let next = sequence.wrapping_add(1);
    if next == 0 {
        1
    } else {
        next
    }
}

pub(crate) fn record_client_tx_mic_frame(
    clients: &ClientRegistry,
    client_id: u64,
    sequence: u32,
    received_at: Instant,
) {
    if let Some(client) = clients.lock_unpoisoned().get_mut(&client_id) {
        client.state.tx_mic_last_arrived_at = Some(received_at);
        if sequence == 0 {
            return;
        }
        if client.state.tx_mic_last_arrived_seq != 0
            && sequence != next_wrapped_sequence(client.state.tx_mic_last_arrived_seq)
        {
            client.state.tx_mic_seq_gap_count = client.state.tx_mic_seq_gap_count.saturating_add(1);
        }
        client.state.tx_mic_last_arrived_seq = sequence;
    }
}

pub(crate) fn tci_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(TCI_READ_BUFFER_BYTES)
        .max_message_size(Some(MAX_TCI_INBOUND_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_TCI_INBOUND_FRAME_BYTES))
}
