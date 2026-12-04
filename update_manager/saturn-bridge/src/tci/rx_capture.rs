//! Read-only, opt-in RX capture control. This stays on the socket reader:
//! waiting behind the hardware command queue would hide an owner-thread stall.
//! A timing-enabled RX stamp is required; no capture is enabled by a request.
use std::time::{Duration, Instant};

use super::*;
use crate::sync_ext::MutexExt;

const MAX_COMMAND_BYTES: usize = 256;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
const SEAL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
enum Request<'a> {
    Probe {
        nonce: u64,
        browser_us: u64,
    },
    Seal {
        nonce: u64,
        trace_id: &'a str,
        media: u64,
        codec: u64,
        stream: u64,
        owner: u64,
    },
}

fn integer(value: &str) -> Option<u64> {
    if value.is_empty() || value.len() > 16 || !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().filter(|n| *n <= MAX_SAFE_INTEGER)
}

fn parse(args: &str) -> Option<Request<'_>> {
    if args.len() > MAX_COMMAND_BYTES {
        return None;
    }
    let parts: Vec<_> = args.split(',').collect();
    match parts.as_slice() {
        ["probe", nonce, browser_us] => Some(Request::Probe {
            nonce: integer(nonce)?,
            browser_us: integer(browser_us)?,
        }),
        ["seal", nonce, trace_id, media, codec, stream, owner]
            if !trace_id.is_empty()
                && trace_id.len() <= 64
                && trace_id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') =>
        {
            Some(Request::Seal {
                nonce: integer(nonce)?,
                trace_id,
                media: integer(media)?,
                codec: integer(codec)?,
                stream: integer(stream)?,
                owner: integer(owner)?,
            })
        }
        _ => None,
    }
}

pub(crate) fn handle_command(
    command: &str,
    clients: &ClientRegistry,
    client_id: u64,
    received_at: Instant,
) -> bool {
    let Some(args) = command.strip_prefix("saturn_rx_trace:") else {
        return false;
    };
    let Some(request) = parse(args) else {
        return true;
    };
    let (index, interval) = match request {
        Request::Probe { .. } => (0, PROBE_INTERVAL),
        Request::Seal { .. } => (1, SEAL_INTERVAL),
    };
    let Some((outbound, media_id)) = ({
        let mut clients = clients.lock_unpoisoned();
        let eligible = clients
            .get(&client_id)
            .is_some_and(|client| client.state.operator_eligible);
        // Only trusted loopback/proxy clients may request a diagnostic export.
        // A receive-only viewer using that proxy remains eligible; no operator
        // role, radio command, permission grant or TX behavior is changed here.
        if !eligible {
            return true;
        }
        let pair = split_session_pair_for_client_in_clients(&clients, client_id);
        let media_id = if let Some(pair) = pair {
            if pair.control_client_id != client_id {
                return true;
            }
            pair.media_client_id
        } else {
            let client = &clients[&client_id];
            if client.state.split.is_some() || client.state.connect_lane_hint.is_some() {
                return true;
            }
            client_id
        };
        let target = clients
            .get(&media_id)
            .filter(|client| client.state.audio_stream_enabled)
            .map(|client| client.outbound.clone());
        let client = clients
            .get_mut(&client_id)
            .expect("checked registered client");
        if client.state.rx_trace_request_at[index]
            .is_some_and(|last| received_at.saturating_duration_since(last) < interval)
        {
            return true;
        }
        client.state.rx_trace_request_at[index] = Some(received_at);
        target.map(|outbound| (outbound, media_id))
    }) else {
        return true;
    };
    let Some(stamp) = outbound.diagnostic_stamp() else {
        return true;
    };
    let Some(anchor) = &stamp.timing else {
        return true;
    };
    if stamp.scope.client_id != media_id {
        return true;
    }
    let trace = &anchor.trace;
    let Some(host_receive_us) = trace.clock_us(received_at) else {
        return true;
    };
    let reply = match request {
        Request::Probe { nonce, browser_us } => {
            let queued_at = Instant::now();
            let Some(host_send_us) = trace.clock_us(queued_at) else {
                return true;
            };
            trace.record_scoped(
                "clock_probe",
                received_at,
                Duration::from_micros(host_send_us.saturating_sub(host_receive_us)),
                anchor.stream_epoch,
                anchor.iq_position,
                nonce,
                false,
                stamp.scope,
            );
            // h3 is sampled before response queueing, not at a wire write. That
            // makes four-timestamp offset bounds conservative through queueing.
            format!(
                "saturn_rx_trace:clock,{nonce},{browser_us},{},{},{},{client_id},{client_id},{media_id},{},{},{},{},{host_receive_us},{host_send_us},handler_queue;",
                trace.trace_id,
                std::process::id(),
                trace.backend,
                stamp.scope.codec_generation,
                stamp.scope.codec,
                anchor.stream_epoch,
                stamp.scope.owner_epoch
            )
        }
        Request::Seal {
            nonce,
            trace_id,
            media,
            codec,
            stream,
            owner,
        } => {
            if trace_id != trace.trace_id
                || media != media_id
                || codec != stamp.scope.codec_generation
                || stream != anchor.stream_epoch
                || owner != stamp.scope.owner_epoch
                || !stamp.current()
            {
                return true;
            }
            trace.record_scoped(
                "browser_incident",
                received_at,
                Duration::ZERO,
                anchor.stream_epoch,
                anchor.iq_position,
                nonce,
                false,
                stamp.scope,
            );
            let status = match trace.request_seal(received_at) {
                Some(true) => "scheduled",
                Some(false) => "ring_sealed",
                None => "busy",
            };
            format!("saturn_rx_trace:seal,{nonce},{trace_id},{media},{codec},{stream},{owner},{status};")
        }
    };
    send_text_to_client(clients, client_id, reply);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_parser_accepts_exact_probe_and_generation_bound_seal() {
        assert_eq!(
            parse("probe,7,1234000"),
            Some(Request::Probe {
                nonce: 7,
                browser_us: 1234000
            })
        );
        assert_eq!(
            parse("seal,8,a1-b2-3,4,5,6,7"),
            Some(Request::Seal {
                nonce: 8,
                trace_id: "a1-b2-3",
                media: 4,
                codec: 5,
                stream: 6,
                owner: 7,
            })
        );
    }

    #[test]
    fn request_parser_rejects_nonfinite_oversized_ambiguous_and_unsafe_tokens() {
        for args in [
            "probe,NaN,1",
            "probe,1,Infinity",
            "probe,1,-1",
            "probe,+1,1",
            "probe,1,1.5",
            "probe,1,9007199254740992",
            "probe,1,1,extra",
            "seal,1,../../trace,1,1,1,1",
            "seal,1,a;bad,1,1,1,1",
            "seal,1,a,1,1,1",
            "seal,1,,1,1,1,1",
        ] {
            assert!(parse(args).is_none(), "{args}");
        }
        assert!(parse(&"a".repeat(MAX_COMMAND_BYTES + 1)).is_none());
    }
}

#[cfg(all(test, feature = "managed-puresignal"))]
mod integration_tests {
    use super::*;
    use crate::rx_audio_trace::{Anchor, Trace};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    fn setup(
        split: bool,
        trusted: bool,
    ) -> (
        ClientRegistry,
        Arc<ClientOutbound>,
        Arc<ClientOutbound>,
        Arc<Trace>,
        Arc<AtomicU64>,
    ) {
        let trace = Trace::fixture(Instant::now() - Duration::from_secs(1));
        let control = ClientOutbound::new();
        control.set_client_id(7);
        let media = if split {
            ClientOutbound::new()
        } else {
            control.clone()
        };
        let media_id = if split { 8 } else { 7 };
        media.set_client_id(media_id);
        let mut clients = BTreeMap::new();
        let mut state = ClientState::default();
        state.operator_eligible = trusted;
        state.audio_stream_enabled = true;
        if split {
            state.split = Some(SplitClientMetadata {
                session_id: "capture-test".into(),
                lane: Some(SplitSocketKind::Control),
                role: Some(TciClientRole::Viewer),
                ignore_media_until: None,
            });
        }
        clients.insert(
            7,
            ClientConnection {
                outbound: control.clone(),
                state: state.clone(),
            },
        );
        if split {
            state.split.as_mut().unwrap().lane = Some(SplitSocketKind::Media);
            clients.insert(
                8,
                ClientConnection {
                    outbound: media.clone(),
                    state,
                },
            );
        }
        let epoch = Arc::new(AtomicU64::new(13));
        let stamp = RxMediaStamp::new(epoch.clone(), 13).with_timing(Anchor {
            trace: trace.clone(),
            iq_position: 123,
            stream_epoch: 12,
        });
        media.enqueue_rx(
            OutboundMessage::AudioFrame {
                receiver: 0,
                sample_rate: 48000,
                channels: 2,
                audio_samples: vec![0.0; 32],
                sequence: 0,
            },
            Some(stamp),
        );
        (Arc::new(Mutex::new(clients)), control, media, trace, epoch)
    }

    fn replies(outbound: &ClientOutbound) -> Vec<String> {
        let mut queues = outbound.queues.lock_unpoisoned();
        let mut replies = Vec::new();
        while let Some(item) = queues.control.pop_front() {
            queues.queued_bytes = queues.queued_bytes.saturating_sub(item.estimated_bytes);
            if let OutboundMessage::Text(text) = item.message {
                replies.push(text);
            }
        }
        replies
    }

    #[test]
    fn clock_binds_both_lanes_and_stays_off_the_hardware_queue() {
        let (clients, control, media, trace, _) = setup(true, true);
        assert!(handle_command(
            "saturn_rx_trace:probe,1,100000",
            &clients,
            7,
            Instant::now()
        ));
        let result = replies(&control);
        assert_eq!(result.len(), 1);
        let fields: Vec<_> = result[0].trim_end_matches(';').split(',').collect();
        assert_eq!(fields.len(), 16);
        assert_eq!(fields[0], "saturn_rx_trace:clock");
        assert_eq!(&fields[6..9], &["7", "7", "8"]);
        assert_eq!(fields[10], "pcm");
        assert_eq!(fields[11], "12");
        assert_eq!(fields[12], "13");
        assert!(fields[13].parse::<u64>().unwrap() <= fields[14].parse::<u64>().unwrap());
        assert!(replies(&media).is_empty());
        assert!(trace
            .fixture_events()
            .iter()
            .any(|(stage, nonce, scope)| *stage == "clock_probe"
                && *nonce == 1
                && scope.client_id == 8));
    }

    #[test]
    fn untrusted_media_lane_and_rate_limited_requests_do_not_reply() {
        let (clients, control, _, _, _) = setup(true, false);
        handle_command("saturn_rx_trace:probe,1,1", &clients, 7, Instant::now());
        assert!(replies(&control).is_empty());
        let (clients, control, media, _, _) = setup(true, true);
        let now = Instant::now();
        handle_command("saturn_rx_trace:probe,1,1", &clients, 8, now);
        assert!(replies(&media).is_empty());
        handle_command("saturn_rx_trace:probe,2,2", &clients, 7, now);
        assert_eq!(replies(&control).len(), 1);
        handle_command(
            "saturn_rx_trace:probe,3,3",
            &clients,
            7,
            now + Duration::from_millis(10),
        );
        assert!(replies(&control).is_empty());
    }

    #[test]
    fn stale_seal_cannot_target_a_new_codec_or_owner_generation() {
        let (clients, control, media, trace, _) = setup(true, true);
        let stamp = media.diagnostic_stamp().unwrap();
        let now = Instant::now();
        let wrong = format!(
            "saturn_rx_trace:seal,1,a-b-1,8,{},12,14",
            stamp.scope.codec_generation
        );
        handle_command(&wrong, &clients, 7, now);
        assert!(trace.fixture_seal_deadline().is_none());
        assert!(replies(&control).is_empty());
        let right = format!(
            "saturn_rx_trace:seal,2,a-b-1,8,{},12,13",
            stamp.scope.codec_generation
        );
        handle_command(&right, &clients, 7, now + SEAL_INTERVAL);
        assert!(trace.fixture_seal_deadline().is_some());
        assert!(replies(&control)[0].ends_with(",scheduled;"));
    }

    #[test]
    fn expired_owner_stamp_cannot_calibrate_a_probe() {
        let (clients, control, media, _, epoch) = setup(true, true);
        assert!(media.diagnostic_stamp().is_some());
        epoch.store(14, Ordering::Release);
        handle_command("saturn_rx_trace:probe,1,1", &clients, 7, Instant::now());
        assert!(media.diagnostic_stamp().is_none());
        assert!(replies(&control).is_empty());
    }

    #[test]
    fn stream_boundary_drops_only_diagnostic_scope_and_preserves_audio() {
        let (clients, _, media, _, _) = setup(true, true);
        let queued_before = media.queues.lock_unpoisoned().audio.len();
        set_client_audio_stream_enabled(&clients, 7, false);
        assert!(media.diagnostic_stamp().is_none());
        assert_eq!(media.queues.lock_unpoisoned().audio.len(), queued_before);
    }
}
