#!/usr/bin/env node
// Replay deterministic availability faults through the real RX AudioWorklet.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import assert from "node:assert/strict";

const [reference, experimental] = process.argv.slice(2);
assert(reference && experimental, "usage: saturn-perf-playout-ab.mjs REFERENCE_HTML EXPERIMENTAL_HTML");

const sampleRate = 48_000;
const quantum = 128;
const packetFrames = 960;
const tagScale = 0.0000001;
const constants = { RX_MSG_QUEUE_MAX_PACKETS: 8, CTRL_READ_IDX: 0, CTRL_WRITE_IDX: 1,
    CTRL_GAIN_IDX: 4, CTRL_MUTED_IDX: 5, TX_MIC_BLOCK_SAMPLES: 1024 };
const hash = bytes => createHash("sha256").update(bytes).digest("hex");

function source(path) {
    const bytes = readFileSync(path);
    const text = bytes.toString();
    const marker = "const WORKLET_SOURCE = " + String.fromCharCode(96);
    const start = text.indexOf(marker);
    const end = text.indexOf(String.fromCharCode(96) + ";", start + marker.length);
    assert(start >= 0 && end > start, "worklet source unavailable");
    return { sha256: hash(bytes), code: text.slice(start + marker.length, end)
        .replace(/\$\{([^}]+)\}/g, (_, key) => {
            assert(key in constants, "missing worklet constant " + key);
            return String(constants[key]);
        }) };
}

function arm(code, stablePlayback, fault) {
    let processorClass;
    const clock = { sampleRate, currentTime: 0,
        AudioWorkletProcessor: class { port = { postMessage() {} }; },
        registerProcessor(name, constructor) {
            if (name === "saturn-rx-player") processorClass = constructor;
        },
    };
    runInNewContext(code, clock);
    const processor = new processorClass({ processorOptions: { boundedPlayback: true, stablePlayback } });
    assert.equal(processor.maxQueueFrames, sampleRate * (stablePlayback ? 0.22 : 0.12));
    let next = 0;
    let firstAudible = null;
    let currentGap = 0;
    let activeOutageCount = 0;
    const gaps = [];
    const latency = [];
    function blocked(sample, durationMs) {
        const first = fault.phaseMs * sampleRate / 1000;
        return sample >= first && sample < first + durationMs * sampleRate / 1000;
    }
    for (let now = 0; now < sampleRate * 4; now += quantum) {
        clock.currentTime = now / sampleRate;
        while (next <= now && !(fault.kind === "hold" && blocked(now, fault.durationMs))) {
            const sentMs = next * 1000 / sampleRate;
            if (!(fault.kind === "loss" && blocked(next, fault.durationMs))) {
                const frames = Float32Array.from({ length: packetFrames }, (_, i) => (next + i + 1) * tagScale);
                processor._onMessage({ type: "audio", left: frames, right: frames,
                    diagnostic: { id: next / packetFrames, sentContextMs: sentMs } });
            }
            next += packetFrames;
        }
        const pcm = [new Float32Array(quantum), new Float32Array(quantum)];
        if (fault.kind === "render" && blocked(now, fault.durationMs)) {
            activeOutageCount += quantum;
        } else {
            processor.process([], [pcm]);
        }
        for (let i = 0; i < quantum; i++) {
            if (pcm[0][i] !== 0) {
                firstAudible ??= now + i;
                if (currentGap) gaps.push(currentGap);
                currentGap = 0;
                const captured = Math.round(pcm[0][i] / tagScale) - 1;
                latency.push((now + i - captured) * 1000 / sampleRate);
            } else if (firstAudible !== null) {
                currentGap++;
            }
        }
    }
    if (currentGap) gaps.push(currentGap);
    latency.sort((a, b) => a - b);
    const ms = samples => samples * 1000 / sampleRate;
    return { phaseMs: fault.phaseMs, bufferCapMs: ms(processor.maxQueueFrames),
        audibleStartMs: ms(firstAudible), gapCount: gaps.length, gapMs: gaps.map(ms),
        latencyP50Ms: latency[Math.floor(latency.length * 0.5)],
        latencyP95Ms: latency[Math.floor(latency.length * 0.95)],
        workletUnderruns: processor.underruns, rebufferCount: processor.rebuffers,
        trimmedMs: ms(processor.trimmedFrames), externalRenderSilenceMs: ms(activeOutageCount),
    };
}

const baseline = source(reference);
const candidate = source(experimental);
const scenarios = [
    { label: "short-delivery-hold", kind: "hold", durationMs: 110 },
    { label: "long-delivery-hold", kind: "hold", durationMs: 1270 },
    { label: "long-audio-source-loss", kind: "loss", durationMs: 1270 },
    { label: "long-client-render-stall", kind: "render", durationMs: 1270 },
];
const results = scenarios.map(fault => ({ ...fault, repetitions: [998, 999, 1000, 1001, 1002].map(phaseMs => ({
    baseline: arm(baseline.code, false, { ...fault, phaseMs }),
    largeReserve: arm(candidate.code, true, { ...fault, phaseMs }),
})) }));
console.log(JSON.stringify({ baselineSha256: baseline.sha256, experimentalSha256: candidate.sha256,
    clock: "deterministic virtual audio render, 48 kHz, 20 ms packets, 128-sample output quantum",
    results }, null, 2));
