//! Best-effort structured telemetry for isolated direct-XDMA validation probes.
//!
//! Probe safety and cleanup always take precedence over diagnostics. Snapshot
//! failures are logged but never change a probe result.

use std::env;
use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_SNAPSHOT_PATH: &str = "/var/lib/saturn-state/xdma-telemetry.json";
const SNAPSHOT_PATH_ENV: &str = "SATURN_BRIDGE_XDMA_TELEMETRY_PATH";

static PROBE_OUTCOME_RECORDED: AtomicBool = AtomicBool::new(false);

/// Fixed storage and no allocation on the measured path. Durations round up
/// to microseconds; p99 is the upper bound of a power-of-two bucket, not an
/// exact percentile. The last bucket uses the observed maximum as its bound.
#[derive(Clone, Debug, Default)]
pub(crate) struct LatencyHistogram {
    buckets: [u64; 32],
    count: u64,
    max_us: u64,
}

impl LatencyHistogram {
    #[cfg(all(test, saturn_bridge_stub_native))]
    pub(crate) fn count(&self) -> u64 {
        self.count
    }
    pub(crate) fn record(&mut self, duration: Duration) {
        let us = duration
            .as_nanos()
            .div_ceil(1_000)
            .min(u128::from(u64::MAX)) as u64;
        let bucket = (u64::BITS - us.saturating_sub(1).leading_zeros()).min(31) as usize;
        self.buckets[bucket] = self.buckets[bucket].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.max_us = self.max_us.max(us);
    }

    /// Low-rate publisher only. Full cumulative buckets allow interval deltas
    /// without subtracting percentiles or treating a session maximum as live.
    pub(crate) fn cumulative_json(&self) -> String {
        let buckets = self
            .buckets
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!("{{\"count\":{},\"max_us\":{},\"buckets\":[{}],\"bucket_model\":\"ceil-us-pow2-last-open\"}}", self.count, self.max_us, buckets)
    }

    fn p99_upper_us(&self) -> u64 {
        self.percentile_upper_us(99)
    }

    fn percentile_upper_us(&self, percent: u64) -> u64 {
        let rank = self.count / 100 * percent + (self.count % 100 * percent).div_ceil(100);
        let mut cumulative = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            cumulative = cumulative.saturating_add(*count);
            if cumulative >= rank {
                return if index == 31 {
                    self.max_us
                } else {
                    (1u64 << index).min(self.max_us)
                };
            }
        }
        self.max_us
    }

    /// Formatting is only for the low-rate telemetry publisher, never the
    /// reader. Prefixes distinguish session totals from reporting intervals.
    pub(crate) fn fields(&self, prefix: &str) -> [(String, TelemetryValue); 4] {
        [
            (
                format!("{prefix}_count"),
                TelemetryValue::number(self.count),
            ),
            (
                format!("{prefix}_max_us"),
                TelemetryValue::number(self.max_us),
            ),
            (
                format!("{prefix}_p99_upper_us"),
                TelemetryValue::number(self.p99_upper_us()),
            ),
            (
                format!("{prefix}_p95_upper_us"),
                TelemetryValue::number(self.percentile_upper_us(95)),
            ),
        ]
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SharedRxPerformance {
    pub(crate) exchange: LatencyHistogram,
    pub(crate) input_pairs: u64,
    pub(crate) audio_frames: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SharedTxPerformance {
    pub(crate) turn: LatencyHistogram,
    pub(crate) pump: LatencyHistogram,
    pub(crate) render: LatencyHistogram,
    pub(crate) output_submission: LatencyHistogram,
    pub(crate) output_gap: LatencyHistogram,
    pub(crate) source_age: LatencyHistogram,
    pub(crate) stop_receipt: LatencyHistogram,
}

fn shared_performance_json(rx: &SharedRxPerformance, tx: &SharedTxPerformance) -> String {
    let mut fields = vec![
        (
            "rx_dsp_input_pairs".into(),
            TelemetryValue::number(rx.input_pairs),
        ),
        (
            "rx_audio_frames".into(),
            TelemetryValue::number(rx.audio_frames),
        ),
    ];
    for (name, histogram) in [
        ("rx_exchange", &rx.exchange),
        ("tx_active_turn", &tx.turn),
        ("tx_feedback_pump", &tx.pump),
        ("tx_render", &tx.render),
        ("tx_output_submission", &tx.output_submission),
        ("tx_output_gap", &tx.output_gap),
        ("tx_source_age", &tx.source_age),
        ("tx_stop_notification_to_receipt", &tx.stop_receipt),
    ] {
        fields.extend(histogram.fields(name));
    }
    let values = fields
        .iter()
        .map(|(name, value)| format!("{}:{}", json_string(name), value.to_json()))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"scope\":\"Bridge session; exchange includes native worker wait; output submission includes backend transfer; source age starts at ingress; stop receipt is backend evidence\",\"metrics\":{{{values}}}}}")
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TelemetryValue {
    Bool(bool),
    Number(String),
    Text(String),
    RawJson(String),
    Null,
}

impl TelemetryValue {
    pub(crate) fn boolean(value: bool) -> Self {
        Self::Bool(value)
    }

    pub(crate) fn number(value: impl Display) -> Self {
        Self::Number(value.to_string())
    }

    pub(crate) fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    /// Only for JSON assembled from fixed field names and numeric data in this process.
    pub(crate) fn raw_json(value: String) -> Self {
        Self::RawJson(value)
    }

    pub(crate) fn optional_number(value: Option<impl Display>) -> Self {
        value.map_or(Self::Null, Self::number)
    }

    fn to_json(&self) -> String {
        match self {
            Self::Bool(value) => value.to_string(),
            Self::Number(value) => {
                if value.parse::<f64>().is_ok_and(|number| number.is_finite()) {
                    value.clone()
                } else {
                    "null".to_string()
                }
            }
            Self::Text(value) => json_string(value),
            Self::RawJson(value) => value.clone(),
            Self::Null => "null".to_string(),
        }
    }
}

pub(crate) fn record_probe_outcome(
    phase: u8,
    probe: &str,
    status: &str,
    cleanup: &str,
    error: Option<&str>,
    metrics: &[(&str, TelemetryValue)],
) {
    PROBE_OUTCOME_RECORDED.store(true, Ordering::Release);
    let path = snapshot_path();
    let document = serialize_snapshot(phase, probe, status, cleanup, error, metrics);
    if let Err(write_error) = write_snapshot_atomic(&path, document.as_bytes(), true) {
        eprintln!(
            "saturn-bridge: could not persist XDMA telemetry snapshot {}: {}",
            path.display(),
            write_error
        );
    }
}

pub(crate) fn record_probe_failure_if_unrecorded(phase: u8, probe: &str, error: &str) {
    if PROBE_OUTCOME_RECORDED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let path = snapshot_path();
    let document = serialize_snapshot(phase, probe, "failed", "guarded", Some(error), &[]);
    if let Err(write_error) = write_snapshot_atomic(&path, document.as_bytes(), true) {
        eprintln!(
            "saturn-bridge: could not persist XDMA telemetry snapshot {}: {}",
            path.display(),
            write_error
        );
    }
}

pub(crate) fn record_runtime_readiness(
    path: &Path,
    status: &str,
    error: Option<&str>,
    metrics: &[(&str, TelemetryValue)],
) -> io::Result<()> {
    let updated_at_ms = unix_time_ms();
    let mut document = format!(
        concat!(
            "{{\n",
            "  \"schema_version\": 1,\n",
            "  \"updated_at_ms\": {},\n",
            "  \"source\": \"saturn-bridge\",\n",
            "  \"backend\": \"xdma\",\n",
            "  \"status\": {},\n",
            "  \"rf_safe\": true,\n",
            "  \"error\": {},\n",
            "  \"metrics\": {{"
        ),
        updated_at_ms,
        json_string(status),
        error.map_or_else(|| "null".to_string(), json_string),
    );
    for (index, (name, value)) in metrics.iter().enumerate() {
        if index == 0 {
            document.push('\n');
        } else {
            document.push_str(",\n");
        }
        document.push_str("    ");
        document.push_str(&json_string(name));
        document.push_str(": ");
        document.push_str(&value.to_json());
    }
    if metrics.is_empty() {
        document.push_str("}\n}\n");
    } else {
        document.push_str("\n  }\n}\n");
    }
    // Runtime records live in /run and are regenerated every second. Atomic
    // rename provides reader coherence; forcing an fsync adds latency to the
    // RX owner without useful crash durability for ephemeral data.
    write_snapshot_atomic(path, document.as_bytes(), false)
}

pub(crate) fn record_runtime_performance(
    path: &Path,
    status: &str,
    metrics: &[(&str, TelemetryValue)],
) -> io::Result<()> {
    record_runtime_readiness(path, status, None, metrics)
}

/// Review-only selected owner marker. Never reuse a Legacy "ready"/RF-safe
/// snapshot for a different owner, or invent normal performance histograms.
#[cfg(feature = "managed-puresignal")]
pub(crate) fn record_shared_review_status(
    path: &Path,
    backend: &str,
    phase: &str,
    counter_json: Option<String>,
) -> io::Result<()> {
    record_shared_host_status(path, backend, phase, counter_json, false, 0, 0)
}

/// Operational receive readiness is separate from RF qualification. Progress
/// counters come from actual received frames; no Legacy DMA metrics or RF-safe
/// claims are fabricated for the shared owner.
#[cfg(feature = "managed-puresignal")]
pub(crate) fn record_shared_host_status(
    path: &Path,
    backend: &str,
    phase: &str,
    counter_json: Option<String>,
    clean_idle: bool,
    rx_frames: u64,
    rx_iq_pairs: u64,
) -> io::Result<()> {
    record_shared_observed_host_status(
        path,
        backend,
        phase,
        counter_json,
        clean_idle,
        rx_frames,
        rx_iq_pairs,
        None,
    )
}

/// Existing acquisition/TCI owners supply these observations. No extra device
/// reader, invented DMA counters, or RF-off assertion is introduced here.
pub(crate) struct SharedHostObservation<'a> {
    pub model: &'a crate::radio_model::RadioModel,
    pub clients: &'a crate::tci::TciClientSnapshot,
    pub ddc_per_second: f64,
    /// Immutable identity captured by the acquisition owner when it opened.
    /// Clock status is deliberately not republished as a live observation.
    pub identity: Option<&'a crate::xdma::SaturnIdentity>,
    pub acquisition_json: Option<&'a str>,
    pub continuity_json: Option<&'a str>,
    pub performance: Option<(&'a SharedRxPerformance, &'a SharedTxPerformance)>,
}

pub(crate) fn record_shared_observed_host_status(
    path: &Path,
    backend: &str,
    phase: &str,
    counter_json: Option<String>,
    clean_idle: bool,
    rx_frames: u64,
    rx_iq_pairs: u64,
    observation: Option<&SharedHostObservation<'_>>,
) -> io::Result<()> {
    let identity = observation.and_then(|o| o.identity).map(|id| {
        format!(",\"product_id\":{},\"pcb_version\":{},\"software_id\":{},\"firmware_major\":{},\"firmware_minor\":{},\"fpga_build_id\":{},\"fallback_config\":{},\"fpga_identity_source\":\"acquisition-owner-session-cache\"",
            id.product_id, id.pcb_version, id.software_id, id.firmware_major,
            id.firmware_minor, id.user_version, id.is_fallback())
    }).unwrap_or_default();
    let observed = observation.map(|o| {
        let d = &o.model.desired;
        // ReadyOff follows completed stop/cleanup; Active follows the backend
        // key receipt. In transitional/failed phases key state stays unknown.
        // Neither receipt is a physical RF measurement (rf_safe stays null).
        let key = if clean_idle { "false" } else if phase == "shared-keyed" { "true" } else { "null" };
        let stream = if clean_idle { "false" } else if matches!(phase, "shared-keyed" | "shared-armed") { "true" } else { "null" };
        format!(",\"frequency_hz\":{},\"sample_rate_hz\":{},\"ddc\":{},\"adc\":{},\"connections\":{},\"client\":{},\"iq\":{},\"audio\":{},\"ddc_s\":{:.3},\"tx_keyed\":{},\"tx_stream\":{},\"tx_state_evidence\":\"shared-lifecycle-backend-receipt; physical RF unverified\"",
            d.iq_center_hz, u32::from(d.ddc0_sample_rate_khz) * 1000, d.rx_ddc_index, d.ddc0_adc,
            o.clients.active_connections, u8::from(o.clients.active), u8::from(o.clients.iq_stream_enabled),
            u8::from(o.clients.audio_stream_enabled), o.ddc_per_second, key, stream)
    }).unwrap_or_default();
    let host = format!("{{\"schema\":\"shared-owner-v1\",\"clean_idle\":{clean_idle},\"receive_ready\":{},\"rx_frames\":{rx_frames},\"rx_iq_pairs\":{rx_iq_pairs}}}",
        clean_idle && phase == "shared-ready-off" && rx_frames >= 4 && rx_iq_pairs >= 1024);
    let document=format!("{{\"schema_version\":1,\"updated_at_ms\":{},\"source\":\"saturn-bridge\",\"backend\":{},\"status\":\"review-only\",\"tx_owner\":\"shared\",\"rf_safe\":null,\"rf_qualified\":false,\"phase\":{},\"metrics\":{{\"pid\":{},\"build_git_sha\":{},\"source_pin\":{},\"app_version\":{},\"pure_signal_available\":{},\"legacy_performance_available\":false,\"rx_counter_v31\":{}{}{}}}}}\n",
        unix_time_ms(),json_string(backend),json_string(phase),std::process::id(),json_string(env!("SATURN_BRIDGE_GIT_SHA")),
        json_string(env!("SATURN_BRIDGE_SOURCE_PIN")),json_string(env!("CARGO_PKG_VERSION")),cfg!(feature = "managed-puresignal"),
        counter_json.unwrap_or_else(||"null".into()), observed, identity);
    // The base schema remains unchanged; append an explicitly named host-only
    // readiness object rather than changing review-only/RF qualification.
    let document = format!(
        "{},\"shared_host\":{host},\"shared_performance\":{},\"shared_acquisition\":{},\"rx_continuity\":{}}}\n",
        document.trim_end().strip_suffix('}').unwrap(),
        observation
            .and_then(|o| o.performance)
            .map_or_else(|| "null".into(), |(rx, tx)| shared_performance_json(rx, tx)),
        observation
            .filter(|_| backend == "xdma")
            .and_then(|o| o.acquisition_json)
            .unwrap_or("null"),
        observation.and_then(|o| o.continuity_json).unwrap_or("null")
    );
    write_snapshot_atomic(path, document.as_bytes(), false)
}

fn snapshot_path() -> PathBuf {
    env::var_os(SNAPSHOT_PATH_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SNAPSHOT_PATH))
}

fn serialize_snapshot(
    phase: u8,
    probe: &str,
    status: &str,
    cleanup: &str,
    error: Option<&str>,
    metrics: &[(&str, TelemetryValue)],
) -> String {
    let updated_at_ms = unix_time_ms();
    let mut document = format!(
        concat!(
            "{{\n",
            "  \"schema_version\": 1,\n",
            "  \"updated_at_ms\": {},\n",
            "  \"source\": \"saturn-bridge\",\n",
            "  \"phase\": {},\n",
            "  \"probe\": {},\n",
            "  \"status\": {},\n",
            "  \"cleanup\": {},\n",
            "  \"error\": {},\n",
            "  \"metrics\": {{"
        ),
        updated_at_ms,
        phase,
        json_string(probe),
        json_string(status),
        json_string(cleanup),
        error.map_or_else(|| "null".to_string(), json_string),
    );
    for (index, (name, value)) in metrics.iter().enumerate() {
        if index == 0 {
            document.push('\n');
        } else {
            document.push_str(",\n");
        }
        document.push_str("    ");
        document.push_str(&json_string(name));
        document.push_str(": ");
        document.push_str(&value.to_json());
    }
    if metrics.is_empty() {
        document.push_str("}\n}\n");
    } else {
        document.push_str("\n  }\n}\n");
    }
    document
}

fn json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character <= '\u{001f}' => {
                escaped.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn write_snapshot_atomic(path: &Path, contents: &[u8], durable: bool) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDMA telemetry path has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let temporary = parent.join(format!(
        ".xdma-telemetry-{}-{nonce}.tmp",
        std::process::id()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        file.write_all(contents)?;
        if durable {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{serialize_snapshot, write_snapshot_atomic, LatencyHistogram, TelemetryValue};
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    #[test]
    fn shared_histograms_report_tail_bounds_and_their_measurement_scope() {
        let mut rx = super::SharedRxPerformance::default();
        let mut tx = super::SharedTxPerformance::default();
        for _ in 0..95 {
            tx.render.record(Duration::from_micros(10));
        }
        for _ in 0..4 {
            tx.render.record(Duration::from_micros(100));
        }
        tx.render.record(Duration::from_micros(10_000));
        assert_eq!(tx.render.percentile_upper_us(95), 16);
        assert_eq!(tx.render.p99_upper_us(), 128);
        assert_eq!(tx.render.max_us, 10_000);
        rx.input_pairs = 2048;
        let json = super::shared_performance_json(&rx, &tx);
        for field in [
            "\"tx_render_count\":100",
            "\"tx_render_p95_upper_us\":16",
            "\"tx_render_p99_upper_us\":128",
            "\"tx_render_max_us\":10000",
            "\"rx_dsp_input_pairs\":2048",
            "\"tx_stop_notification_to_receipt_count\":0",
            "source age starts at ingress",
            "stop receipt is backend evidence",
        ] {
            assert!(json.contains(field), "missing {field}: {json}");
        }
    }

    #[cfg(feature = "managed-puresignal")]
    #[test]
    fn shared_owner_reports_cached_identity_without_inventing_live_clock_status() {
        let path = std::env::temp_dir().join(format!(
            "saturn-shared-identity-{}.json",
            std::process::id()
        ));
        let model = crate::radio_model::RadioModel::new(
            6, 7_200_000, 0, 384, 24, 16384, false, 16384, false,
        );
        let clients = crate::tci::TciClientSnapshot::default();
        let identity = crate::xdma::SaturnIdentity {
            product_id: 1,
            pcb_version: 2,
            software_id: 4,
            firmware_major: 1,
            firmware_minor: 31,
            clock_mask: 15,
            user_version: 0x53460004,
        };
        for known in [true, false] {
            let observation = super::SharedHostObservation {
                model: &model,
                clients: &clients,
                ddc_per_second: 1.,
                identity: known.then_some(&identity),
                performance: None,
                continuity_json: None,
                acquisition_json: known.then_some(
                    "{\"schema\":\"xdma-acquisition-study-v1\",\"counters\":{\"dma_reads\":7}}",
                ),
            };
            super::record_shared_observed_host_status(
                &path,
                "xdma",
                "shared-ready-off",
                None,
                true,
                8,
                2048,
                Some(&observation),
            )
            .unwrap();
            let document = fs::read_to_string(&path).unwrap();
            let parsed = std::process::Command::new("python3")
                .args(["-c", "import json,sys; json.load(open(sys.argv[1]))"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                parsed.status.success(),
                "{}",
                String::from_utf8_lossy(&parsed.stderr)
            );
            assert!(document.contains(concat!(
                "\"app_version\":\"",
                env!("CARGO_PKG_VERSION"),
                "\""
            )));
            assert!(document.contains("\"pure_signal_available\":true"));
            assert_eq!(document.contains("\"firmware_minor\":31"), known);
            assert_eq!(document.contains("\"fpga_build_id\":1397096452"), known);
            assert_eq!(
                document.contains("\"fpga_identity_source\":\"acquisition-owner-session-cache\""),
                known
            );
            assert_eq!(document.contains("\"dma_reads\":7"), known);
            assert!(!document.contains("\"clock_mask\":"));
            assert!(document.contains("\"rf_safe\":null"));
            assert!(document.contains("\"rf_qualified\":false"));
            super::record_shared_observed_host_status(
                &path,
                "p2",
                "shared-ready-off",
                None,
                true,
                8,
                2048,
                Some(&observation),
            )
            .unwrap();
            let p2 = fs::read_to_string(&path).unwrap();
            assert!(p2.contains("\"shared_acquisition\":null"));
            assert!(!p2.contains("\"dma_reads\":7"));
        }
        fs::remove_file(path).unwrap();
    }
    #[cfg(feature = "managed-puresignal")]
    #[test]
    fn shared_host_receive_readiness_requires_idle_and_actual_progress_without_rf_claims() {
        let path = std::env::temp_dir().join(format!(
            "saturn-shared-host-ready-{}.json",
            std::process::id()
        ));
        for (phase, idle, frames, pairs, ready) in [
            ("shared-ready-off", true, 8, 2048, true),
            ("shared-ready-off", false, 8, 2048, false),
            ("shared-keyed", true, 8, 2048, false),
            ("shared-ready-off", true, 0, 0, false),
        ] {
            super::record_shared_host_status(&path, "xdma", phase, None, idle, frames, pairs)
                .unwrap();
            let s = fs::read_to_string(&path).unwrap();
            assert!(s.contains(&format!("\"receive_ready\":{ready}")));
            assert!(s.contains("\"status\":\"review-only\""));
            assert!(s.contains("\"rf_safe\":null"));
            assert!(s.contains("\"rf_qualified\":false"));
            assert!(!s.contains("\"dma_reads\":"));
        }
        fs::remove_file(path).unwrap();
    }
    #[cfg(feature = "managed-puresignal")]
    #[test]
    fn selected_review_owner_cannot_leave_stale_legacy_ready_or_fake_rf_safe_metrics() {
        let directory = std::env::temp_dir().join(format!(
            "saturn-shared-status-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("ready.json");
        fs::write(&path, b"{\"status\":\"ready\",\"rf_safe\":true}").unwrap();
        super::record_shared_review_status(&path, "xdma", "shared-keyed", None).unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"status\":\"review-only\""));
        assert!(contents.contains("\"rf_safe\":null"));
        assert!(contents.contains("\"rf_qualified\":false"));
        assert!(contents.contains("\"legacy_performance_available\":false"));
        assert!(!contents.contains("\"status\":\"ready\""));
        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn latency_histogram_reports_bounded_p99_and_exact_rounded_max() {
        let mut latency = LatencyHistogram::default();
        assert_eq!(latency.p99_upper_us(), 0);
        latency.record(Duration::ZERO);
        latency.record(Duration::from_nanos(1));
        latency.record(Duration::from_nanos(1001));
        assert_eq!(latency.buckets[0], 2);
        assert_eq!(latency.buckets[1], 1);
        assert_eq!(latency.max_us, 2);
        assert_eq!(latency.p99_upper_us(), 2);

        let mut latency = LatencyHistogram::default();
        for _ in 0..99 {
            latency.record(Duration::from_micros(9));
        }
        latency.record(Duration::from_micros(1000));
        assert_eq!(latency.count, 100);
        assert_eq!(latency.p99_upper_us(), 16);
        assert_eq!(latency.max_us, 1000);
        assert_eq!(
            latency.fields("test")[2],
            ("test_p99_upper_us".into(), TelemetryValue::number(16))
        );
        let mut long = LatencyHistogram::default();
        long.record(Duration::MAX);
        assert_eq!(long.p99_upper_us(), u64::MAX);
    }

    #[test]
    fn snapshot_json_escapes_errors_and_preserves_metric_types() {
        let document = serialize_snapshot(
            5,
            "guarded-tx",
            "failed",
            "verified",
            Some("bad \"power\"\nreading"),
            &[
                ("fifo_lwm", TelemetryValue::number(2342)),
                ("rf_cleanup", TelemetryValue::boolean(true)),
                ("antenna", TelemetryValue::text("ANT1")),
                (
                    "unavailable_mask",
                    TelemetryValue::optional_number(None::<u32>),
                ),
            ],
        );
        assert!(document.contains("\"phase\": 5"));
        assert!(document.contains("\"error\": \"bad \\\"power\\\"\\nreading\""));
        assert!(document.contains("\"fifo_lwm\": 2342"));
        assert!(document.contains("\"rf_cleanup\": true"));
        assert!(document.contains("\"antenna\": \"ANT1\""));
        assert!(document.contains("\"unavailable_mask\": null"));
    }

    #[test]
    fn receiver_counter_object_is_not_quoted_as_text() {
        let payload = "{\"schema\":\"rxc1-v1\",\"status\":\"unsupported\",\"ddc\":[]}";
        let document = serialize_snapshot(
            0,
            "runtime",
            "ready",
            "none",
            None,
            &[(
                "rx_counter_v31",
                TelemetryValue::raw_json(payload.to_string()),
            )],
        );
        assert!(document.contains(&format!("\"rx_counter_v31\": {payload}")));
        assert!(!document.contains("\"rx_counter_v31\": \"{"));
    }

    #[test]
    fn snapshot_write_atomically_replaces_the_previous_file() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "saturn-xdma-telemetry-test-{}-{nonce}",
            std::process::id()
        ));
        let path = root.join("xdma-telemetry.json");
        write_snapshot_atomic(&path, b"{\"status\":\"first\"}\n", true).unwrap();
        write_snapshot_atomic(&path, b"{\"status\":\"second\"}\n", true).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"status\":\"second\"}\n"
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
