#!/usr/bin/env python3
"""Synthetic contract tests for the v2 capture analyzer; no physical claims."""
import copy
import importlib.util
import json
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('capture_analysis', ROOT / 'FPGA/lab/scripts/saturn-audio-analyze-capture.py')
A = importlib.util.module_from_spec(spec)
spec.loader.exec_module(A)


def inputs():
    scope = {'trace_id': 'a-b-1', 'pid': 123, 'backend': 'DirectXdma', 'request_client_id': 7,
        'control_client_id': 7, 'media_client_id': 8, 'codec_generation': 2, 'codec': 'pcm',
        'stream_epoch': 12, 'owner_epoch': 13}
    local = {'connected': True, 'connectionGeneration': 2, 'codecGeneration': 3,
        'workletGeneration': 4, 'codec': 'pcm', 'contextState': 'running', 'workletMode': 'msg'}
    host = {'schema': 'saturn-rx-audio-host-v2', 'pid': 123, 'backend': 'DirectXdma', 'trace_id': 'a-b-1',
        'clock': 'host monotonic microseconds from session trace start', 'trace_contention_drops': 0,
        'events': [{'stage': 'audio_write_complete', 'at_us': b + 995000, 'duration_us': 1000,
            'epoch': 12, 'detail': seq, 'client_id': 8, 'codec_generation': 2, 'owner_epoch': 13, 'codec': 'pcm'}
            for seq, b in [(10, 990000), (11, 1010000)]]}
    segment = {'generation': 1, 'started_at_us': 100000, 'local': local, 'host': scope,
        'probes': [{'nonce': str(i), 'browser_send_us': b, 'host_receive_us': b + 1002000,
            'host_send_us': b + 1003000, 'browser_receive_us': b + 10000,
            'host_timestamp_stage': 'handler_queue'} for i, b in enumerate([100000, 1100000, 2100000], 1)],
        'context_anchors': [{'performance_before_us': c-100, 'context_us': c, 'performance_after_us': c+100,
            'sample_rate': 48000, 'context_state': 'running'} for c in [500000, 1500000]],
        'incidents': [{'start_context_ms': 1000, 'observed_at_us': 1050000}]}
    rows = [{'id': i, 'sequence': seq, 'arrivedAtMs': b/1000, 'captureGeneration': 1,
        'connectionGeneration': 2, 'codecGeneration': 3, 'workletGeneration': 4, 'contextState': 'running'}
        for i, (seq, b) in enumerate([(10, 990000), (11, 1010000)], 1)]
    browser = {'generation': 4, 'capture': {'schema': 'saturn-rx-audio-capture-v2', 'enabled': True,
        'segments': [segment]}, 'events': [{'generation': 4, 'startContextMs': 1000, 'missingFrames': 128,
            'bufferingFrames': 256, 'before': rows[:1], 'recovery': rows[1:]}], 'latest': None}
    return host, browser


def run(host, browser, **kwargs):
    options = {'browser_error_us': 100, 'host_error_us': 1, 'relative_drift_ppm': 100,
        'max_probe_distance_us': 1000000, 'context_error_us': 3000, 'context_drift_ppm': 100}
    options.update(kwargs)
    return A.analyze(json.dumps(host).encode(), json.dumps(browser).encode(), **options)


class Capture(unittest.TestCase):
    def test_scoped_sequence_join_and_both_clock_maps_bound_known_origin(self):
        result = run(*inputs())
        self.assertEqual(len(result['matched_packets']), 2)
        for packet in result['matched_packets']:
            lo, hi = packet['arrival_minus_local_write_us_bounds']
            self.assertLessEqual(lo, 5000)
            self.assertGreaterEqual(hi, 5000)
        lo, hi = result['episodes'][0]['start_host_us_bounds']
        self.assertLessEqual(lo, 2000000)
        self.assertGreaterEqual(hi, 2000000)
        self.assertEqual(result['historical_issue'], 'UNRESOLVED')
        self.assertEqual(result['release_qualification'], 'NOT_EVALUATED')

    def test_other_listener_same_sequence_cannot_contaminate_selected_media_lane(self):
        host, browser = inputs()
        other = copy.deepcopy(host['events'][0]); other['client_id'] = 99; other['at_us'] = 0
        host['events'].append(other)
        self.assertEqual(len(run(host, browser)['matched_packets']), 2)

    def test_wrong_host_origin_pid_or_backend_is_refused(self):
        for field, value in [('trace_id', 'a-b-2'), ('pid', 124), ('backend', 'P2')]:
            host, browser = inputs(); host[field] = value
            with self.subTest(field=field), self.assertRaises(A.EvidenceError): run(host, browser)

    def test_mixed_browser_scope_is_refused(self):
        for field in ['captureGeneration', 'connectionGeneration', 'codecGeneration', 'workletGeneration']:
            host, browser = inputs(); browser['events'][0]['before'][0][field] += 1
            with self.subTest(field=field), self.assertRaisesRegex(A.EvidenceError, 'crosses'): run(host, browser)

    def test_in_flight_packet_cannot_be_relabelled_after_a_capture_boundary(self):
        host, browser = inputs(); browser['capture']['segments'][0]['started_at_us'] = 1000000
        with self.assertRaisesRegex(A.EvidenceError, 'predates'): run(host, browser)

    def test_incident_without_frozen_generation_bound_prehistory_is_refused(self):
        host, browser = inputs(); browser['events'][0]['before'] = []
        with self.assertRaisesRegex(A.EvidenceError, 'prehistory'): run(host, browser)

    def test_ambiguous_host_or_browser_sequence_reuse_is_refused(self):
        host, browser = inputs(); host['events'].append(copy.deepcopy(host['events'][0]))
        with self.assertRaisesRegex(A.EvidenceError, 'host sequence'): run(host, browser)
        host, browser = inputs(); browser['events'][0]['recovery'][0]['sequence'] = 10
        with self.assertRaisesRegex(A.EvidenceError, 'browser sequence'): run(host, browser)

    def test_bad_clock_probes_and_inconsistent_offset_intersection_are_refused(self):
        host, browser = inputs(); probes = browser['capture']['segments'][0]['probes']
        probes[1]['host_receive_us'] += 1000000; probes[1]['host_send_us'] += 1000000
        with self.assertRaisesRegex(A.EvidenceError, 'empty intersection'): run(host, browser)
        host, browser = inputs(); browser['capture']['segments'][0]['probes'][0]['host_send_us'] = 0
        with self.assertRaisesRegex(A.EvidenceError, 'reversed'): run(host, browser)

    def test_probe_and_context_coverage_cannot_be_extrapolated_unboundedly(self):
        host, browser = inputs()
        with self.assertRaises(A.EvidenceError): run(host, browser, max_probe_distance_us=100)
        browser['capture']['segments'][0]['context_anchors'][0]['context_us'] = 1100000
        with self.assertRaisesRegex(A.EvidenceError, 'anchor coverage'): run(host, browser)

    def test_context_precision_budget_includes_render_quantum(self):
        with self.assertRaisesRegex(A.EvidenceError, 'render quantum'): run(*inputs(), context_error_us=1)

    def test_context_clock_step_and_suspension_are_refused(self):
        host, browser = inputs(); browser['capture']['segments'][0]['context_anchors'][1]['context_us'] += 100000
        with self.assertRaisesRegex(A.EvidenceError, 'bounds conflict'): run(host, browser)
        host, browser = inputs(); browser['capture']['segments'][0]['local']['contextState'] = 'suspended'
        with self.assertRaisesRegex(A.EvidenceError, 'active postMessage'): run(host, browser)

    def test_negative_local_write_interval_is_preserved(self):
        host, browser = inputs()
        for event in host['events']: event['at_us'] += 100000
        result = run(host, browser)
        self.assertLess(result['matched_packets'][0]['arrival_minus_local_write_us_bounds'][1], 0)

    def test_packet_timestamp_error_is_added_beyond_probe_offset_error(self):
        host, browser = inputs()
        for probe in browser['capture']['segments'][0]['probes']:
            sent = probe['browser_send_us']
            probe['browser_receive_us'] = sent
            probe['host_receive_us'] = probe['host_send_us'] = sent + 1000000
        result = run(host, browser, browser_error_us=100, host_error_us=10,
                     relative_drift_ppm=0)
        # Offset error ±110 plus independent arrival ±100 and host write ±10.
        self.assertEqual(result['matched_packets'][0]['arrival_minus_local_write_us_bounds'], [4780, 5220])

    def test_retained_host_probe_events_bind_the_browser_calibration(self):
        host, browser = inputs()
        probe = browser['capture']['segments'][0]['probes'][1]
        event = {**host['events'][0], 'stage': 'clock_probe', 'detail': int(probe['nonce']),
            'at_us': probe['host_receive_us'], 'duration_us': probe['host_send_us'] - probe['host_receive_us']}
        host['events'].append(event)
        self.assertEqual(run(host, browser)['clock_probe_host_events'], {'matched': 1, 'not_retained': 2})
        event['at_us'] += 1
        with self.assertRaisesRegex(A.EvidenceError, 'disagrees'): run(host, browser)
        event['client_id'] = 99
        self.assertEqual(run(host, browser)['clock_probe_host_events'], {'matched': 0, 'not_retained': 3})

    def test_unmatched_host_events_and_contention_are_reported_without_a_causal_claim(self):
        host, browser = inputs(); host['events'].pop(); host['trace_contention_drops'] = 2
        result = run(host, browser)
        self.assertEqual(result['unmatched_browser_sequences'], [11])
        self.assertEqual(result['trace_contention_drops'], 2)
        self.assertEqual(result['historical_issue'], 'UNRESOLVED')

    def test_duplicate_json_keys_and_nonfinite_values_are_refused(self):
        for raw in [b'{"x":1,"x":2}', b'{"x":NaN}', b'{"x":Infinity}']:
            with self.subTest(raw=raw), self.assertRaises(A.EvidenceError): A.decode(raw)

    def test_multiple_matching_incidents_require_an_explicit_generation(self):
        host, browser = inputs()
        second = copy.deepcopy(browser['capture']['segments'][0]); second['generation'] = 2
        browser['capture']['segments'].append(second)
        with self.assertRaisesRegex(A.EvidenceError, 'select exactly one'): run(host, browser)
        self.assertEqual(run(host, browser, generation=1)['capture_generation'], 1)

    def test_diagnostic_text_section_round_trips_the_exact_raw_hash(self):
        host, browser = inputs()
        host_raw = json.dumps(host).encode()
        browser_raw = ('diagnostic heading\n\nRX underrun recorder (metadata):\n' + json.dumps(browser)).encode()
        result = A.analyze(host_raw, browser_raw, browser_error_us=100, host_error_us=1, relative_drift_ppm=100,
            max_probe_distance_us=1000000, context_error_us=3000, context_drift_ppm=100)
        import hashlib
        self.assertEqual(result['source_sha256']['browser'], hashlib.sha256(browser_raw).hexdigest())


if __name__ == '__main__': unittest.main()
