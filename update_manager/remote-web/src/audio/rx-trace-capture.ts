/** Bounded metadata capture for RX diagnostics; does not alter audio or RF state. */
export type RxCaptureLocalScope = {
  connected: boolean;
  connectionGeneration: number;
  codecGeneration: number;
  workletGeneration: number;
  codec: string;
  contextState: string;
  workletMode: string;
};

type HostScope = {
  trace_id: string;
  pid: number;
  backend: string;
  request_client_id: number;
  control_client_id: number;
  media_client_id: number;
  codec_generation: number;
  codec: string;
  stream_epoch: number;
  owner_epoch: number;
};
type Probe = {
  nonce: string;
  browser_send_us: number;
  host_receive_us: number;
  host_send_us: number;
  browser_receive_us: number;
  host_timestamp_stage: 'handler_queue';
};
type ContextAnchor = {
  performance_before_us: number;
  context_us: number;
  performance_after_us: number;
  sample_rate: number;
  context_state: 'running';
};
type Segment = {
  generation: number;
  reason: string;
  started_at_us: number;
  ended_at_us?: number;
  local: RxCaptureLocalScope;
  host: HostScope | null;
  probes: Probe[];
  context_anchors: ContextAnchor[];
  incidents: {start_context_ms: number; observed_at_us: number}[];
  seal_status: string;
};

type Pending = {kind: 'probe' | 'seal'; generation: number; sent_us: number};
const MAX_PROBES = 128;
const MAX_ANCHORS = 128;
const MAX_SEGMENTS = 4;
const MAX_PENDING = 8;
const PROBE_MS = 500;
const PENDING_MS = 5000;
const SEAL_RETRY_MS = 5500;
const safeInteger = (value: unknown): value is number =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
const micros = (ms: number): number => Math.floor(ms * 1000);
const digits = (value: string): number | null => {
  if (!/^\d{1,16}$/.test(value)) return null;
  const parsed = Number(value);
  return safeInteger(parsed) ? parsed : null;
};
const validLocal = (scope: RxCaptureLocalScope): boolean => scope.connected === true &&
  scope.contextState === 'running' && scope.workletMode === 'msg' &&
  ['pcm', 'opus'].includes(scope.codec) &&
  [scope.connectionGeneration, scope.codecGeneration, scope.workletGeneration].every(safeInteger);

export class RxTraceCapture {
  readonly enabled: boolean;
  private warmupMs: number;
  private active: Segment | null = null;
  private completed: Segment[] = [];
  private pending = new Map<string, Pending>();
  private serial = 0;
  private nonce = 0;
  private lastProbeMs = -Infinity;
  private lastSealMs = -Infinity;
  private lastPerformanceUs = 0;
  private discardedReplies = 0;
  private droppedSegments = 0;
  private earlyIncidents = 0;
  private discardedIncidents = 0;

  constructor(enabled = false, warmupMs = 3000) {
    this.enabled = enabled;
    this.warmupMs = Number.isFinite(warmupMs) ? Math.max(0, warmupMs) : 3000;
  }

  private roll(reason: string, local: RxCaptureLocalScope, atUs: number): void {
    if (this.active) {
      this.active.ended_at_us = atUs;
      this.completed.push(this.active);
      if (this.completed.length >= MAX_SEGMENTS) {
        this.completed.shift();
        this.droppedSegments += 1;
      }
    }
    this.pending.clear();
    this.lastProbeMs = -Infinity;
    this.lastSealMs = -Infinity;
    this.active = {
      generation: ++this.serial, reason, started_at_us: atUs, local: {...local},
      host: null, probes: [], context_anchors: [], incidents: [], seal_status: 'not_requested',
    };
  }

  observeState(local: RxCaptureLocalScope, nowMs: number): void {
    if (!this.enabled || !Number.isFinite(nowMs) || nowMs < 0) return;
    const nowUs = micros(nowMs);
    const reversed = nowUs < this.lastPerformanceUs;
    this.lastPerformanceUs = nowUs;
    if (!this.active || reversed || JSON.stringify(this.active.local) !== JSON.stringify(local)) {
      this.roll(reversed ? 'performance-clock-reversal' : 'local-scope-change', local, nowUs);
    }
  }

  /** Call on every AudioContext statechange, even if two transitions occur between ticks. */
  reset(reason: string, nowMs: number): void {
    if (this.enabled && this.active && Number.isFinite(nowMs) && nowMs >= 0) {
      this.roll(reason.slice(0, 80), this.active.local, micros(nowMs));
    }
  }

  contextAnchor(beforeMs: number, contextSeconds: number, afterMs: number, sampleRate: number): void {
    const segment = this.active;
    if (!this.enabled || !segment || !validLocal(segment.local) ||
        ![beforeMs, contextSeconds, afterMs, sampleRate].every(Number.isFinite) ||
        beforeMs < 0 || contextSeconds < 0 || beforeMs > afterMs ||
        sampleRate < 8000 || sampleRate > 384000) return;
    const anchor: ContextAnchor = {performance_before_us: micros(beforeMs),
      context_us: micros(contextSeconds * 1000), performance_after_us: micros(afterMs),
      sample_rate: sampleRate, context_state: 'running'};
    const previous = segment.context_anchors[segment.context_anchors.length - 1];
    if (previous && (anchor.context_us < previous.context_us ||
        anchor.performance_before_us < previous.performance_before_us)) {
      this.roll('context-clock-reversal', segment.local, anchor.performance_after_us);
    }
    this.active!.context_anchors.push(anchor);
    if (this.active!.context_anchors.length > MAX_ANCHORS) this.active!.context_anchors.shift();
  }

  tick(nowMs: number): string[] {
    const segment = this.active;
    if (!this.enabled || !segment || !validLocal(segment.local) ||
        !Number.isFinite(nowMs) || nowMs < 0) return [];
    const nowUs = micros(nowMs);
    for (const [nonce, request] of this.pending) {
      if (nowUs - request.sent_us > PENDING_MS * 1000) this.pending.delete(nonce);
    }
    const commands: string[] = [];
    const host = segment.host;
    if (host && segment.incidents.length && segment.probes.length >= 2 &&
        !['scheduled', 'ring_sealed'].includes(segment.seal_status) &&
        nowMs - this.lastSealMs >= SEAL_RETRY_MS && this.pending.size < MAX_PENDING) {
      const nonce = String(++this.nonce);
      this.pending.set(nonce, {kind: 'seal', generation: segment.generation, sent_us: nowUs});
      this.lastSealMs = nowMs;
      segment.seal_status = 'awaiting_reply';
      commands.push(`saturn_rx_trace:seal,${nonce},${host.trace_id},${host.media_client_id},${host.codec_generation},${host.stream_epoch},${host.owner_epoch};`);
    }
    if (nowMs - this.lastProbeMs >= PROBE_MS && this.pending.size < MAX_PENDING) {
      const nonce = String(++this.nonce);
      this.pending.set(nonce, {kind: 'probe', generation: segment.generation, sent_us: nowUs});
      this.lastProbeMs = nowMs;
      commands.push(`saturn_rx_trace:probe,${nonce},${nowUs};`);
    }
    return commands;
  }

  observe(text: string, receivedMs: number): void {
    if (!this.enabled || !Number.isFinite(receivedMs) || receivedMs < 0) return;
    const receivedUs = micros(receivedMs);
    for (const command of text.split(';')) {
      if (!command.startsWith('saturn_rx_trace:') || command.length > 512) continue;
      const parts = command.slice('saturn_rx_trace:'.length).split(',');
      const p = (index: number): string => parts[index] ?? '';
      const pending = this.pending.get(p(1));
      const segment = this.active;
      if (!pending || !segment || !validLocal(segment.local) ||
          pending.generation !== segment.generation || receivedUs < pending.sent_us ||
          receivedUs - pending.sent_us > PENDING_MS * 1000) {
        this.discardedReplies += 1;
        continue;
      }
      this.pending.delete(p(1));
      if (p(0) === 'clock' && pending.kind === 'probe' && parts.length === 16) {
        const indexes = [2, 4, 6, 7, 8, 9, 11, 12, 13, 14];
        const numbers = indexes.map(index => digits(p(index)));
        if (numbers.some(value => value === null) || digits(p(2)) !== pending.sent_us ||
            !/^[a-f0-9-]{1,64}$/.test(p(3)) || !/^[A-Za-z0-9_]{1,32}$/.test(p(5)) ||
            p(10) !== segment.local.codec || p(15) !== 'handler_queue') {
          this.discardedReplies += 1; continue;
        }
        const host: HostScope = {trace_id: p(3), pid: Number(p(4)), backend: p(5),
          request_client_id: Number(p(6)), control_client_id: Number(p(7)), media_client_id: Number(p(8)),
          codec_generation: Number(p(9)), codec: p(10), stream_epoch: Number(p(11)), owner_epoch: Number(p(12))};
        if (!host.pid || !host.media_client_id || !host.control_client_id ||
            host.control_client_id !== host.request_client_id || Number(p(13)) > Number(p(14))) {
          this.discardedReplies += 1; continue;
        }
        if (!segment.host || JSON.stringify(segment.host) !== JSON.stringify(host)) {
          // The response calibrates the clock, but cannot identify packets that
          // arrived before we first observed this host scope. Start their
          // capture generation at B4, keeping this probe for calibration only.
          this.roll(segment.host ? 'host-scope-change' : 'host-scope-bound', segment.local, receivedUs);
        }
        this.active!.host = host;
        this.active!.probes.push({nonce: p(1), browser_send_us: pending.sent_us,
          host_receive_us: Number(p(13)), host_send_us: Number(p(14)),
          browser_receive_us: receivedUs, host_timestamp_stage: 'handler_queue'});
        if (this.active!.probes.length > MAX_PROBES) this.active!.probes.shift();
      } else if (p(0) === 'seal' && pending.kind === 'seal' && parts.length === 8 && segment.host &&
          p(2) === segment.host.trace_id && digits(p(3)) === segment.host.media_client_id &&
          digits(p(4)) === segment.host.codec_generation && digits(p(5)) === segment.host.stream_epoch &&
          digits(p(6)) === segment.host.owner_epoch && ['scheduled', 'ring_sealed', 'busy'].includes(p(7))) {
        segment.seal_status = p(7);
      } else this.discardedReplies += 1;
    }
  }

  incident(startContextMs: number, observedMs: number,
      before: readonly Record<string, unknown>[] = []): void {
    const segment = this.active;
    if (!this.enabled || !segment || !validLocal(segment.local) ||
        !Number.isFinite(startContextMs) || startContextMs < 0 ||
        !Number.isFinite(observedMs) || observedMs < 0) return;
    // The Worklet freezes this history when the episode begins. Delayed
    // telemetry (including a still-active old episode) cannot inherit the
    // scope at observation time and seal a newly bound host trace.
    if (!Array.isArray(before) || before.length === 0 || before.length > 96 ||
        before.some(row => !row || row.captureGeneration !== segment.generation ||
          row.connectionGeneration !== segment.local.connectionGeneration ||
          row.codecGeneration !== segment.local.codecGeneration ||
          row.workletGeneration !== segment.local.workletGeneration ||
          row.contextState !== 'running' || typeof row.arrivedAtMs !== 'number' ||
          !Number.isFinite(row.arrivedAtMs) || micros(row.arrivedAtMs) < segment.started_at_us ||
          row.arrivedAtMs > observedMs || typeof row.receivedContextMs !== 'number' ||
          !Number.isFinite(row.receivedContextMs) || row.receivedContextMs < 0 ||
          row.receivedContextMs > startContextMs)) {
      this.discardedIncidents += 1;
      return;
    }
    if (micros(observedMs) - segment.started_at_us < this.warmupMs * 1000 || segment.probes.length < 2) {
      this.earlyIncidents += 1;
      return;
    }
    if (segment.incidents.some(incident => incident.start_context_ms === startContextMs)) return;
    segment.incidents.push({start_context_ms: startContextMs, observed_at_us: micros(observedMs)});
    if (segment.incidents.length > 8) segment.incidents.shift();
  }

  packetScope(): object | null {
    if (!this.enabled || !this.active || !validLocal(this.active.local)) return null;
    return {captureGeneration: this.active.generation,
      connectionGeneration: this.active.local.connectionGeneration,
      codecGeneration: this.active.local.codecGeneration,
      workletGeneration: this.active.local.workletGeneration};
  }

  snapshot(): object {
    return {schema: 'saturn-rx-audio-capture-v2', enabled: this.enabled,
      warmup_ms: this.warmupMs, probe_interval_ms: PROBE_MS,
      timestamp_units: 'microseconds', host_timestamp_stage: 'request handler / response queue',
      context_anchor_scope: 'read bracket only; render-quantum and timer precision require explicit analysis bounds',
      unsupported_paths: ['sab', 'legacy'], discarded_replies: this.discardedReplies,
      dropped_segments: this.droppedSegments, early_incidents: this.earlyIncidents,
      discarded_incidents: this.discardedIncidents,
      segments: JSON.parse(JSON.stringify([...this.completed, ...(this.active ? [this.active] : [])]))};
  }
}
