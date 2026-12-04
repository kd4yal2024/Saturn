import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
import {stripTypeScriptTypes} from 'node:module';
import {RxTraceCapture} from '../../src/audio/rx-trace-capture.ts';

const scope = (overrides = {}) => ({connected: true, connectionGeneration: 2,
  codecGeneration: 3, workletGeneration: 4, codec: 'pcm', contextState: 'running',
  workletMode: 'msg', ...overrides});
const last = capture => capture.snapshot().segments.at(-1);
const beforeIncident = (capture, arrivedAtMs) => [{...capture.packetScope(),
  arrivedAtMs, receivedContextMs: arrivedAtMs, contextState: 'running'}];
function open(options = {}) {
  const capture = new RxTraceCapture(options.enabled ?? true, options.warmupMs ?? 0);
  capture.observeState(scope(), 0);
  return capture;
}
function reply(command, overrides = {}) {
  const [kind, nonce, sent] = command.slice('saturn_rx_trace:'.length).replace(';', '').split(',');
  assert.equal(kind, 'probe');
  const values = ['clock', nonce, sent, 'a-b-1', '123', 'DirectXdma', '7', '7', '8', '2', 'pcm', '12', '13',
    String(Number(sent) + 1_002_000), String(Number(sent) + 1_003_000), 'handler_queue'];
  for (const [index, value] of Object.entries(overrides)) values[Number(index)] = String(value);
  return `saturn_rx_trace:${values.join(',')};`;
}
function probe(capture, now, overrides = {}) {
  const command = capture.tick(now).find(command => command.startsWith('saturn_rx_trace:probe,'));
  assert.ok(command, 'probe is due');
  capture.observe(reply(command, overrides), now + 10);
  return command;
}

test('disabled captures emit no commands, state or packet metadata', () => {
  const capture = open({enabled: false});
  capture.contextAnchor(1, 0.001, 2, 48000);
  capture.incident(1, 1000);
  assert.deepEqual(capture.tick(1000), []);
  assert.equal(capture.packetScope(), null);
  assert.equal(capture.snapshot().segments.length, 0);
});

test('four-timestamp probes bind the trace and split control/media identities', () => {
  const capture = open();
  probe(capture, 100);
  probe(capture, 600);
  const segment = last(capture);
  assert.equal(segment.host.control_client_id, 7);
  assert.equal(segment.host.media_client_id, 8);
  assert.equal(segment.host.trace_id, 'a-b-1');
  assert.equal(segment.host.codec_generation, 2);
  assert.equal(segment.host.stream_epoch, 12);
  assert.equal(segment.reason, 'host-scope-bound');
  assert.equal(segment.started_at_us, 110000);
  assert.ok(segment.probes[0].browser_send_us < segment.started_at_us,
    'first binding probe is calibration only; packet scope begins at its receipt');
  assert.equal(segment.probes.length, 2);
  assert.deepEqual(segment.probes[0], {nonce: '1', browser_send_us: 100000,
    host_receive_us: 1102000, host_send_us: 1103000, browser_receive_us: 110000,
    host_timestamp_stage: 'handler_queue'});
  assert.deepEqual(capture.packetScope(), {captureGeneration: segment.generation,
    connectionGeneration: 2, codecGeneration: 3, workletGeneration: 4});
});

test('probe timestamps conservatively bound an asymmetric transport with queueing', () => {
  const capture = open();
  probe(capture, 100);
  const p = last(capture).probes[0];
  const lower = p.host_send_us - p.browser_receive_us;
  const upper = p.host_receive_us - p.browser_send_us;
  assert.ok(lower <= 1_000_000 && upper >= 1_000_000);
  assert.notEqual((lower + upper) / 2, 1_000_000, 'half RTT is not silently assumed');
});

test('responses require exact browser timestamp echo and current nonce', () => {
  const capture = open();
  const command = capture.tick(100)[0];
  capture.observe(reply(command, {2: 100001}), 110);
  capture.observe(reply(command), 111);
  assert.equal(last(capture).probes.length, 0);
  assert.equal(capture.snapshot().discarded_replies, 2);
});

test('late and duplicate replies are excluded', () => {
  const capture = open();
  const first = probe(capture, 100);
  capture.observe(reply(first), 120);
  const second = capture.tick(600)[0];
  capture.observe(reply(second), 5700);
  assert.equal(last(capture).probes.length, 1);
});

test('malformed host identities, unsafe numbers and reversed timestamps are refused', () => {
  for (const fields of [{3: '../../file'}, {4: 'NaN'}, {6: 6}, {8: 0}, {9: '9007199254740992'},
    {10: 'opus'}, {13: 2000000, 14: 1000000}, {15: 'wire_time'}]) {
    const capture = open();
    probe(capture, 100, fields);
    assert.equal(last(capture).probes.length, 0, JSON.stringify(fields));
  }
});

test('reconnect, codec and worklet changes start separate segments and expire pending probes', () => {
  for (const change of [{connectionGeneration: 3}, {codecGeneration: 4}, {workletGeneration: 5}]) {
    const capture = open();
    probe(capture, 100);
    const delayed = capture.tick(600)[0];
    capture.observeState(scope(change), 602);
    capture.observe(reply(delayed), 610);
    assert.equal(capture.snapshot().segments.length, 3);
    assert.equal(last(capture).probes.length, 0);
    assert.equal(last(capture).host, null);
  }
});

test('host trace, media, codec, stream and owner changes never merge into prior scope', () => {
  for (const change of [{3: 'a-b-2'}, {8: 9}, {9: 3}, {11: 13}, {12: 14}]) {
    const capture = open();
    probe(capture, 100);
    probe(capture, 600, change);
    assert.equal(capture.snapshot().segments.length, 3);
    assert.equal(last(capture).reason, 'host-scope-change');
    assert.equal(last(capture).probes.length, 1);
  }
});

test('suspension and unsupported SAB or legacy paths cannot emit capture probes', () => {
  for (const change of [{contextState: 'suspended'}, {contextState: 'closed'},
    {workletMode: 'sab'}, {workletMode: 'legacy'}, {connected: false}]) {
    const capture = open();
    probe(capture, 100);
    capture.observeState(scope(change), 500);
    assert.deepEqual(capture.tick(600), []);
    assert.equal(capture.packetScope(), null);
  }
});

test('explicit AudioContext transition invalidates even a same-state sample between ticks', () => {
  const capture = open();
  const delayed = capture.tick(100)[0];
  capture.reset('context-state-running', 105);
  capture.observe(reply(delayed), 110);
  assert.equal(last(capture).reason, 'context-state-running');
  assert.equal(last(capture).probes.length, 0);
});

test('context anchors retain the read bracket and reset at reversed context time', () => {
  const capture = open();
  capture.contextAnchor(100, 1.0, 100.5, 48000);
  assert.deepEqual(last(capture).context_anchors[0], {performance_before_us: 100000,
    context_us: 1000000, performance_after_us: 100500, sample_rate: 48000, context_state: 'running'});
  capture.contextAnchor(500, 0.5, 501, 48000);
  assert.equal(last(capture).reason, 'context-clock-reversal');
  assert.equal(last(capture).context_anchors.length, 1);
});

test('performance clock reversal starts a new segment', () => {
  const capture = open();
  capture.observeState(scope(), 500);
  probe(capture, 500);
  capture.observeState(scope(), 100);
  assert.equal(last(capture).reason, 'performance-clock-reversal');
  assert.equal(last(capture).probes.length, 0);
});

test('probe traffic and pending metadata are bounded even with no replies', () => {
  const capture = open();
  let count = 0;
  for (let time = 0; time < 10000; time += 10) count += capture.tick(time).length;
  assert.ok(count <= 20);
  assert.ok(count >= 8);
  assert.equal(capture.snapshot().segments.length, 1);
});

test('long captures bound probes, anchors and segment history', () => {
  const capture = open();
  for (let i = 0; i < 300; i++) {
    probe(capture, i * 500);
    capture.contextAnchor(i * 500, i / 2, i * 500 + 1, 48000);
  }
  assert.equal(last(capture).probes.length, 128);
  assert.equal(last(capture).context_anchors.length, 128);
  for (let i = 0; i < 20; i++) capture.reset('new-context', 200000 + i);
  assert.equal(capture.snapshot().segments.length, 4);
  assert.ok(capture.snapshot().dropped_segments > 0);
});

test('browser incident sends a generation-bound seal after warmup and two probes', () => {
  const capture = open({warmupMs: 3000});
  probe(capture, 100);
  probe(capture, 600);
  capture.incident(500, 1000, beforeIncident(capture, 200));
  assert.equal(last(capture).incidents.length, 0);
  capture.incident(3100, 3200, beforeIncident(capture, 3090));
  const commands = capture.tick(3200);
  const seal = commands.find(command => command.startsWith('saturn_rx_trace:seal,'));
  assert.match(seal, /^saturn_rx_trace:seal,\d+,a-b-1,8,2,12,13;$/);
  const nonce = seal.split(',')[1];
  capture.observe(`saturn_rx_trace:seal,${nonce},a-b-1,8,2,12,13,scheduled;`, 3210);
  assert.equal(last(capture).seal_status, 'scheduled');
  assert.ok(capture.tick(10000).every(command => !command.startsWith('saturn_rx_trace:seal,')));
});

test('seal acknowledgement must match every host generation and retries stay rate-limited', () => {
  const capture = open();
  probe(capture, 100); probe(capture, 600);
  capture.incident(610, 620, beforeIncident(capture, 609));
  const seal = capture.tick(700).find(command => command.startsWith('saturn_rx_trace:seal,'));
  const nonce = seal.split(',')[1];
  capture.observe(`saturn_rx_trace:seal,${nonce},a-b-1,8,2,12,14,scheduled;`, 710);
  assert.equal(last(capture).seal_status, 'awaiting_reply');
  assert.ok(!capture.tick(6000).some(command => command.startsWith('saturn_rx_trace:seal,')));
  assert.ok(capture.tick(6300).some(command => command.startsWith('saturn_rx_trace:seal,')));
});

test('a delayed active episode cannot seal a newly bound host generation', () => {
  const capture = open({warmupMs: 3000});
  probe(capture, 100);
  const oldHistory = beforeIncident(capture, 200);
  probe(capture, 600, {3: 'a-b-2'});
  probe(capture, 1100, {3: 'a-b-2'});
  capture.incident(300, 4000, oldHistory);
  assert.equal(last(capture).incidents.length, 0);
  assert.ok(capture.tick(4000).every(command => !command.startsWith('saturn_rx_trace:seal,')));
  assert.equal(capture.snapshot().discarded_incidents, 1);
  capture.incident(4100, 4200, beforeIncident(capture, 4090));
  assert.equal(last(capture).incidents.length, 1);
  assert.ok(capture.tick(4200).some(command => command.startsWith('saturn_rx_trace:seal,')));
});

test('incident prehistory must be present, current, and earlier than its start', () => {
  const invalid = [[], null,
    [{captureGeneration: 1}],
    [{arrivedAtMs: 100}], [{receivedContextMs: 700}], [{contextState: 'suspended'}]];
  for (const candidate of invalid) {
    const capture = open();
    probe(capture, 100); probe(capture, 600);
    const before = candidate?.map(row => ({...beforeIncident(capture, 200)[0], ...row})) ?? candidate;
    capture.incident(610, 620, before);
    assert.equal(last(capture).incidents.length, 0, JSON.stringify(candidate));
  }
});

test('the actual worklet preserves packet capture scope through its incident history', () => {
  const template = readFileSync(new URL('../../../templates/saturn-remote-next.html', import.meta.url), 'utf8');
  const match = template.match(/const WORKLET_SOURCE = `([\s\S]*?)`;\n/);
  assert.ok(match);
  // Interpolations refer only to existing ring control slot constants.
  const values = {CTRL_READ_IDX: 0, CTRL_WRITE_IDX: 1, CTRL_UNDERRUN_IDX: 2,
    CTRL_OVERFLOW_IDX: 3, CTRL_GAIN_IDX: 4, CTRL_MUTED_IDX: 5, TX_MIC_BLOCK_SAMPLES: 1024};
  const source = match[1].replace(/\$\{([A-Z_]+)\}/g, (_, name) => String(values[name]));
  let Processor;
  const context = {sampleRate: 48000, currentTime: 0, Float32Array, Uint32Array,
    AudioWorkletProcessor: class {constructor() {this.port = {postMessage() {}};}},
    registerProcessor: (name, implementation) => {if (name === 'saturn-rx-player') Processor = implementation;}};
  vm.runInNewContext(source, context);
  const worklet = new Processor();
  const capture = open();
  probe(capture, 100); probe(capture, 600);
  const packetScope = capture.packetScope();
  context.currentTime = 0.7;
  worklet._onMessage({type: 'audio', left: new Float32Array(256), right: new Float32Array(256),
    diagnostic: {id: 1, sequence: 101, ...packetScope,
      arrivedAtMs: 650, contextState: 'running', sentContextMs: 650}});
  assert.equal(worklet.rxHistory[0].captureGeneration, packetScope.captureGeneration);
  assert.equal(worklet.rxHistory[0].sequence, 101);
  assert.equal(worklet.maxQueueFrames, 5760, 'the existing 120 ms cap is unchanged');
  worklet._recordShortfall(128);
  capture.incident(worklet.rxEpisode.startContextMs, 710, worklet.rxEpisode.before);
  assert.equal(last(capture).incidents.length, 1, 'actual frozen Worklet history satisfies the generation fence');
});


test('actual Opus submission and output keep the ingress scope across a delayed host-scope change', () => {
  const template = readFileSync(new URL('../../../templates/saturn-remote-next.html', import.meta.url), 'utf8');
  const opus = readFileSync(new URL('../../src/audio/rx-opus.ts', import.meta.url), 'utf8');
  const queueCode = stripTypeScriptTypes(opus.slice(opus.indexOf('export type RxOpusPendingEntry')))
    .replace('export function createRxOpusPendingQueue', 'function createRxOpusPendingQueue');
  const makeQueue = vm.runInNewContext(`${queueCode}; createRxOpusPendingQueue`, {RX_OPUS_PENDING_MAX_AGE_MS: 1000});
  const source = template.slice(template.indexOf('    function createRxOpusDecoder('),
    template.indexOf('    function handleBinaryFrame('));
  const capture = open();
  capture.observeState(scope({codec: 'opus'}), 0);
  probe(capture, 100, {10: 'opus'});
  const original = capture.packetScope();
  let now = 590, outputCallback, played, closed = false;
  class Decoder {
    constructor(callbacks) {outputCallback = callbacks.output;}
    configure() {}
    decode() {}
    close() {}
  }
  const context = {performance: {now: () => now},
    state: {audioCtx: {state: 'running'}, audioStreaming: true},
    rxAudioCodecSession: {accepted: 'opus'},
    rxOpus: {epoch: 0, decoder: null, decoderChannels: 0, pending: makeQueue(),
      malformedRun: 0, opusFrames: 0, opusBytes: 0, opusWindowBytes: 0,
      decodedFrames: 0, decoderFramesOutput: 0, decoderFramesSubmitted: 0},
    rxTraceCapture: capture, syncRxTraceCapture() {}, txReceiveSuppressionActive: () => false,
    recordRxAudioArrival: () => ({arrivalGapMs: 20, sequenceGap: false}),
    playRxDecodedAudio: frame => {played = frame;},
    fallbackRxAudioToPcm: reason => assert.fail(reason),
    logEvent() {},
    _next: {parseRxOpusPacket: () => ({frames: 960, sampleRate: 48000, channels: 2, sequence: 10, payload: new Uint8Array(10)}),
      RX_OPUS_FRAME_DURATION_US: 20000, rxOpusBacklogAction: () => 'none', rxOpusStalled: () => false,
      copyRxOpusAudio: () => ({frames: 960, sampleRate: 48000, left: new Float32Array(960), right: new Float32Array(960)})},
    AudioDecoder: Decoder, EncodedAudioChunk: class {constructor(input) {Object.assign(this, input);}},
  };
  vm.createContext(context);
  vm.runInContext(`${source}; handleOpusAudioFrame(new ArrayBuffer(74));`, context);
  probe(capture, 600, {3: 'a-b-2', 10: 'opus'});
  assert.notEqual(capture.packetScope().captureGeneration, original.captureGeneration);
  now = 620;
  outputCallback({timestamp: 200000, numberOfChannels: 2, close() {closed = true;}});
  assert.equal(played.captureScope.captureGeneration, original.captureGeneration);
  assert.equal(played.header.sequence, 10);
  assert.equal(closed, true);
});
