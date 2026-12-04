#!/usr/bin/env python3
"""Analyze scoped RX host/browser v2 metadata with explicit clock error bounds.

This performs no network, hardware, installation or qualification operation.
Local write completion can occur after browser arrival: the interval reported
here is deliberately not called network latency. Timer precision and relative
clock-drift bounds are supplied by the operator, not inferred from round trips.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path

MAX_BYTES = 32 * 1024 * 1024


class EvidenceError(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise EvidenceError(message)


def number(value, name, *, integer=False, maximum=2**53 - 1):
    require(type(value) in (int, float), f'{name}: expected a number')
    require(math.isfinite(value) and 0 <= value <= maximum, f'{name}: out of range')
    require(not integer or value == int(value), f'{name}: expected an integer')
    return int(value) if integer else float(value)


def pairs(items):
    result = {}
    for key, value in items:
        require(key not in result, f'duplicate JSON key {key}')
        result[key] = value
    return result


def decode(raw, *, browser=False):
    text = raw.decode('utf-8')
    if browser and not text.lstrip().startswith('{'):
        marker = 'RX underrun recorder ('
        require(text.count(marker) == 1, 'missing/ambiguous recorder section')
        text = text.split(marker, 1)[1].split('\n', 1)[1]
    def invalid(value):
        raise EvidenceError(f'non-finite JSON value {value}')
    return json.loads(text, object_pairs_hook=pairs, parse_constant=invalid)


def read(path):
    with Path(path).open('rb') as source:
        raw = source.read(MAX_BYTES + 1)
    require(len(raw) <= MAX_BYTES, 'input exceeds 32 MiB')
    return raw


def offset_bounds(browser_us, probes, rho, max_distance, *, browser_error=0, host_error=0, require_bracket=True):
    # Same conservative inequalities as the separately tested v1 analyzer.
    require(min(abs(browser_us - b1) + 2 * browser_error for b1, _, _, _ in probes) <= max_distance,
            'packet is too far from the nearest clock probe')
    if require_bracket:
        require(min(p[0] for p in probes) + browser_error <= browser_us - browser_error
                and browser_us + browser_error <= max(p[3] for p in probes) - browser_error,
                'packet arrival is outside clock-probe coverage')
    low = max(h3 - b4 - host_error - browser_error
              - rho * (abs(browser_us - b4) + 2 * browser_error) for _, _, h3, b4 in probes)
    high = min(h2 - b1 + host_error + browser_error
               + rho * (abs(browser_us - b1) + 2 * browser_error) for b1, h2, _, _ in probes)
    require(low <= high, 'clock bounds have empty intersection; mixed origin, step, or drift bound violated')
    return low, high


def context_bounds(context_us, anchors, rho, max_distance, browser_error, context_error):
    require(len(anchors) >= 2, 'at least two AudioContext read brackets required')
    require(min(a[1] for a in anchors) + context_error <= context_us - context_error
            and context_us + context_error <= max(a[1] for a in anchors) - context_error,
            'incident is outside AudioContext anchor coverage')
    require(min(abs(context_us - a[1]) + 2 * context_error for a in anchors) <= max_distance,
            'incident is too far from an AudioContext anchor')
    lower = max(context_us + before - ctx - browser_error - 2 * context_error
                - rho * (abs(context_us - ctx) + 2 * context_error) for before, ctx, _ in anchors)
    upper = min(context_us + after - ctx + browser_error + 2 * context_error
                + rho * (abs(context_us - ctx) + 2 * context_error) for _, ctx, after in anchors)
    require(lower <= upper, 'AudioContext bounds conflict; suspension, clock step or insufficient error budget')
    return lower, upper


def analyze(host_raw, browser_raw, *, generation=None, browser_error_us, host_error_us,
            relative_drift_ppm, max_probe_distance_us, context_error_us, context_drift_ppm):
    browser_error = number(browser_error_us, 'browser timestamp error')
    host_error = number(host_error_us, 'host timestamp error')
    context_error = number(context_error_us, 'AudioContext timestamp error')
    rho = number(relative_drift_ppm, 'relative drift ppm', maximum=10000) / 1_000_000
    context_rho = number(context_drift_ppm, 'AudioContext drift ppm', maximum=10000) / 1_000_000
    distance = number(max_probe_distance_us, 'maximum probe distance')
    require(distance > 0, 'maximum probe distance must be positive')
    host = decode(host_raw)
    browser = decode(browser_raw, browser=True)
    require(isinstance(host, dict) and host.get('schema') == 'saturn-rx-audio-host-v2', 'host v2 required')
    require(host.get('clock') == 'host monotonic microseconds from session trace start', 'wrong host clock')
    number(host.get('pid'), 'host pid', integer=True)
    capture = browser.get('capture') if isinstance(browser, dict) else None
    require(isinstance(capture, dict) and capture.get('schema') == 'saturn-rx-audio-capture-v2'
            and capture.get('enabled') is True, 'enabled browser capture v2 required')
    segments = capture.get('segments')
    require(isinstance(segments, list) and len(segments) <= 4, 'invalid segment list')
    candidates = [segment for segment in segments if isinstance(segment, dict)
                  and isinstance(segment.get('host'), dict)
                  and segment['host'].get('trace_id') == host.get('trace_id')
                  and (generation is None and segment.get('incidents') or segment.get('generation') == generation)]
    require(len(candidates) == 1, 'select exactly one incident segment with --generation')
    segment = candidates[0]
    local = segment.get('local')
    scope = segment['host']
    require(isinstance(local, dict) and local.get('connected') is True and
            local.get('contextState') == 'running' and local.get('workletMode') == 'msg',
            'capture segment is not an active postMessage RX session')
    require(scope.get('pid') == host.get('pid') and scope.get('backend') == host.get('backend'), 'host identity mismatch')
    require(isinstance(host.get('trace_id'), str) and host['trace_id'], 'missing host trace ID')
    require(scope.get('codec') in ('pcm', 'opus') and scope['codec'] == local.get('codec'), 'codec mismatch')
    for key in ('pid', 'request_client_id', 'control_client_id', 'media_client_id', 'codec_generation', 'stream_epoch', 'owner_epoch'):
        number(scope.get(key), key, integer=True)
    require(scope['control_client_id'] == scope['request_client_id'] and
            scope['control_client_id'] > 0 and scope['media_client_id'] > 0, 'invalid split socket binding')
    for key in ('connectionGeneration', 'codecGeneration', 'workletGeneration'):
        number(local.get(key), key, integer=True)
    gen = number(segment.get('generation'), 'capture generation', integer=True)
    segment_start = number(segment.get('started_at_us'), 'segment start', integer=True)
    probes_raw = segment.get('probes')
    require(isinstance(probes_raw, list) and 2 <= len(probes_raw) <= 128, 'at least two bounded clock probes required')
    probes, nonces = [], set()
    for probe in probes_raw:
        require(isinstance(probe, dict) and probe.get('host_timestamp_stage') == 'handler_queue', 'wrong clock timestamp stage')
        nonce = probe.get('nonce')
        require(isinstance(nonce, str) and nonce not in nonces and nonce.isdigit(), 'missing/duplicate probe nonce')
        nonces.add(nonce)
        b1, h2, h3, b4 = [number(probe.get(key), key, integer=True) for key in
                          ('browser_send_us', 'host_receive_us', 'host_send_us', 'browser_receive_us')]
        require(b1 <= b4 and h2 <= h3, 'reversed probe timestamps')
        probes.append((b1, h2, h3, b4))
    for b1, _, _, b4 in probes:
        offset_bounds((b1 + b4) / 2, probes, rho, distance,
                      browser_error=browser_error, host_error=host_error, require_bracket=False)
    anchors_raw = segment.get('context_anchors')
    require(isinstance(anchors_raw, list) and 2 <= len(anchors_raw) <= 128, 'AudioContext anchors required')
    anchors = []
    for anchor in anchors_raw:
        require(isinstance(anchor, dict) and anchor.get('context_state') == 'running', 'non-running context anchor')
        before, ctx, after = [number(anchor.get(key), key, integer=True) for key in
                              ('performance_before_us', 'context_us', 'performance_after_us')]
        rate = number(anchor.get('sample_rate'), 'sample rate')
        require(8000 <= rate <= 384000 and before <= after, 'invalid context anchor')
        require(context_error >= 128 / rate * 1_000_000,
                'AudioContext timestamp error must include at least one render quantum')
        anchors.append((before, ctx, after))
    require(all(a[0] <= b[0] and a[1] <= b[1] for a, b in zip(anchors, anchors[1:])), 'context clock reversal')
    host_events = host.get('events')
    require(isinstance(host_events, list) and len(host_events) <= 4096, 'invalid host ring')
    drops = number(host.get('trace_contention_drops'), 'trace contention drops', integer=True)
    writes, retained_probes = {}, {}
    for event in host_events:
        require(isinstance(event, dict), 'invalid host event')
        if event.get('stage') not in ('audio_write_complete', 'clock_probe'): continue
        if not (type(event.get('client_id')) is int and type(event.get('codec_generation')) is int and
                type(event.get('owner_epoch')) is int and type(event.get('epoch')) is int and
                event.get('client_id') == scope['media_client_id'] and
                event.get('codec_generation') == scope['codec_generation'] and
                event.get('owner_epoch') == scope['owner_epoch'] and
                event.get('epoch') == scope['stream_epoch'] and event.get('codec') == scope['codec']): continue
        at = number(event.get('at_us'), 'host event timestamp', integer=True)
        duration = number(event.get('duration_us'), 'host event duration', integer=True)
        if event['stage'] == 'clock_probe':
            nonce = str(number(event.get('detail'), 'host probe nonce', integer=True))
            if nonce in nonces:
                require(nonce not in retained_probes, 'ambiguous retained host probe nonce')
                retained_probes[nonce] = (at, at + duration)
            continue
        seq = number(event.get('detail'), 'sequence', integer=True, maximum=2**32 - 1)
        require(seq not in writes, 'ambiguous host sequence reuse in this client generation')
        writes[seq] = event
    for probe, (_, h2, h3, _) in zip(probes_raw, probes):
        retained = retained_probes.get(probe['nonce'])
        require(retained is None or retained == (h2, h3),
                'browser clock probe disagrees with its retained host event')
    episodes = browser.get('events')
    require(isinstance(episodes, list) and len(episodes) <= 8, 'invalid browser episode list')
    latest = browser.get('latest') or {}
    require(isinstance(latest, dict), 'invalid latest recorder')
    if latest.get('activeEpisode') is not None and browser.get('generation') == local['workletGeneration']:
        episodes = [*episodes, {**latest['activeEpisode'], 'generation': browser['generation']}]
    packets, selected_episodes, seen_starts = {}, [], set()
    incidents = segment.get('incidents')
    require(isinstance(incidents, list) and len(incidents) <= 8, 'invalid capture incident list')
    require(all(isinstance(item, dict) for item in incidents), 'invalid capture incident')
    wanted_starts = {number(item.get('start_context_ms'), 'incident start') for item in incidents}
    for episode in episodes:
        require(isinstance(episode, dict), 'invalid episode')
        if episode.get('generation') != local['workletGeneration']: continue
        start = number(episode.get('startContextMs'), 'episode start')
        if start not in wanted_starts: continue
        require(start not in seen_starts, 'duplicate incident start')
        seen_starts.add(start)
        for name in ('before', 'recovery'):
            rows = episode.get(name, [])
            require(isinstance(rows, list) and len(rows) <= 200, 'invalid incident packet history')
            if name == 'before': require(rows, 'incident has no generation-bound prehistory')
            for row in rows:
                require(isinstance(row, dict), 'invalid packet metadata')
                require(type(row.get('captureGeneration')) is int and row.get('captureGeneration') == gen and
                        all(type(row.get(key)) is int and row.get(key) == local[key]
                        for key in ('connectionGeneration', 'codecGeneration', 'workletGeneration')),
                        'incident history crosses a capture/connection/codec/worklet generation')
                require(row.get('contextState') == 'running', 'packet observed during suspended context')
                pid = number(row.get('id'), 'packet ID', integer=True)
                packet = {'id': pid, 'sequence': number(row.get('sequence'), 'packet sequence', integer=True, maximum=2**32 - 1),
                          'browser_arrival_us': number(row.get('arrivedAtMs'), 'packet arrival') * 1000}
                require(packet['browser_arrival_us'] >= segment_start, 'packet predates the observed capture boundary')
                require(pid not in packets or packet == packets[pid], 'packet ID reused with conflicting metadata')
                packets[pid] = packet
        b_low, b_high = context_bounds(start * 1000, anchors, context_rho, distance, browser_error, context_error)
        h_low = b_low + offset_bounds(b_low, probes, rho, distance,
                    browser_error=browser_error, host_error=host_error)[0]
        h_high = b_high + offset_bounds(b_high, probes, rho, distance,
                    browser_error=browser_error, host_error=host_error)[1]
        selected_episodes.append({'start_context_ms': start,
            'start_browser_us_bounds': [b_low, b_high], 'start_host_us_bounds': [h_low, h_high],
            'missing_frames': number(episode.get('missingFrames'), 'missing frames', integer=True),
            'buffering_frames': number(episode.get('bufferingFrames'), 'buffering frames', integer=True)})
    require(selected_episodes, 'no complete matching incident retained in the browser recorder')
    ordered = sorted(packets.values(), key=lambda p: p['id'])
    require(all(a['browser_arrival_us'] <= b['browser_arrival_us'] for a, b in zip(ordered, ordered[1:])), 'browser clock reversal')
    require(len({p['sequence'] for p in ordered}) == len(ordered), 'ambiguous browser sequence reuse')
    matched, unmatched = [], []
    for packet in ordered:
        event = writes.get(packet['sequence'])
        if event is None:
            unmatched.append(packet['sequence']); continue
        low, high = offset_bounds(packet['browser_arrival_us'], probes, rho, distance,
                    browser_error=browser_error, host_error=host_error)
        matched.append({**packet, 'host_write_complete_us': event['at_us'],
            'host_queue_to_write_us': event['duration_us'],
            # Probe error terms bound the offset. Converting the packet's own
            # timestamp also needs its independent additive browser error.
            'arrival_minus_local_write_us_bounds': [packet['browser_arrival_us'] + low - event['at_us'] - browser_error - host_error,
                                                  packet['browser_arrival_us'] + high - event['at_us'] + browser_error + host_error]})
    require(matched, 'no generation-bound packet sequence joins')
    return {'schema': 'saturn-rx-audio-analysis-v2', 'status': 'CAPTURE_ANALYZED',
        'historical_issue': 'UNRESOLVED', 'release_qualification': 'NOT_EVALUATED',
        'source_sha256': {'host': hashlib.sha256(host_raw).hexdigest(), 'browser': hashlib.sha256(browser_raw).hexdigest()},
        'capture_generation': gen, 'host_scope': scope, 'browser_scope': local,
        'assumptions': {'browser_timestamp_error_us': browser_error, 'host_timestamp_error_us': host_error,
            'context_timestamp_error_us': context_error, 'max_relative_drift_ppm': relative_drift_ppm,
            'max_context_drift_ppm': context_drift_ppm, 'max_probe_distance_us': distance},
        'trace_contention_drops': drops,
        'clock_probe_host_events': {'matched': len(retained_probes),
            'not_retained': len(probes) - len(retained_probes)},
        'episodes': selected_episodes, 'matched_packets': matched,
        'unmatched_browser_sequences': unmatched,
        'interpretation': 'Bounds are conditional on the supplied precision/drift budgets. The signed local write-completion interval is not network latency. Context timing is render timing, not measured acoustic output. Missing host events do not prove missing transmitted audio.'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('host')
    parser.add_argument('browser')
    parser.add_argument('--generation', type=int)
    parser.add_argument('--browser-timestamp-error-us', type=float, required=True)
    parser.add_argument('--host-timestamp-error-us', type=float, required=True)
    parser.add_argument('--context-timestamp-error-us', type=float, required=True)
    parser.add_argument('--max-relative-drift-ppm', type=float, required=True)
    parser.add_argument('--max-context-drift-ppm', type=float, required=True)
    parser.add_argument('--max-probe-distance-us', type=float, required=True)
    parser.add_argument('--output')
    args = parser.parse_args()
    try:
        result = analyze(read(args.host), read(args.browser), generation=args.generation,
            browser_error_us=args.browser_timestamp_error_us, host_error_us=args.host_timestamp_error_us,
            context_error_us=args.context_timestamp_error_us, relative_drift_ppm=args.max_relative_drift_ppm,
            context_drift_ppm=args.max_context_drift_ppm, max_probe_distance_us=args.max_probe_distance_us)
        text = json.dumps(result, indent=2) + '\n'
        if args.output:
            with Path(args.output).open('x', encoding='utf-8') as output:
                output.write(text)
        else:
            print(text, end='')
    except (EvidenceError, ValueError, OSError, UnicodeError, KeyError, TypeError, IndexError) as error:
        parser.exit(2, f'Capture analysis refused: {error}\n')


if __name__ == '__main__':
    main()
