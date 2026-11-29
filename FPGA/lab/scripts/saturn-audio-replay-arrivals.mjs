#!/usr/bin/env node
// Replay a native Bridge socket-arrival trace through the shipped Worklet.
// The virtual clock isolates playout decisions from the browser scheduler.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";

const [htmlFile, ...logs] = process.argv.slice(2);
assert(htmlFile && logs.length, "usage: saturn-audio-replay-arrivals.mjs TEMPLATE LOG...");
const html = readFileSync(htmlFile, "utf8");
const marker = "const WORKLET_SOURCE = " + String.fromCharCode(96);
const opening = html.indexOf(marker);
assert(opening >= 0, "Worklet source missing");
const start = opening + marker.length;
const end = html.indexOf(String.fromCharCode(96) + ";", start);
assert(end > start, "Worklet source unterminated");
const constants = { CTRL_READ_IDX: 0, CTRL_WRITE_IDX: 1, CTRL_GAIN_IDX: 4,
    CTRL_MUTED_IDX: 5, TX_MIC_BLOCK_SAMPLES: 1024 };
const source = html.slice(start, end).replace(/\$\{([^}]+)\}/g, (_, key) => {
    assert(key in constants, `Unknown Worklet constant ${key}`);
    return String(constants[key]);
});

const rate = 48_000;
const quantum = 128;
const toMs = frames => frames * 1000 / rate;

function replay(record) {
    let Processor;
    const clock = {
        sampleRate: rate,
        currentTime: 0,
        AudioWorkletProcessor: class {
            port = { postMessage() {} };
        },
        registerProcessor(name, constructor) {
            if (name === "saturn-rx-player") Processor = constructor;
        },
    };
    runInNewContext(source, clock);
    const player = new Processor({ processorOptions: { boundedPlayback: true } });
    assert.equal(player.maxQueueFrames, rate * 0.120);
    assert.equal(record.packet_frames, 960);
    assert(record.arrivals.length > 0);

    const tagged = new Float32Array(record.packet_frames).fill(0.5);
    const output = [[new Float32Array(quantum), new Float32Array(quantum)]];
    let index = 0;
    let audibleStart = null;
    let missing = 0;
    let openGap = 0;
    const gaps = [];
    for (let frame = 0; frame < rate * record.duration_ms / 1000; frame += quantum) {
        clock.currentTime = frame / rate;
        while (index < record.arrivals.length && record.arrivals[index][0] <= clock.currentTime * 1e6) {
            player._onMessage({ type: "audio", left: tagged, right: tagged,
                diagnostic: { id: index, sequence: record.arrivals[index][1],
                    sentContextMs: clock.currentTime * 1000 } });
            index++;
        }
        player.process([], output);
        for (const [offset, sample] of output[0][0].entries()) {
            if (sample !== 0) {
                audibleStart ??= frame + offset;
                if (openGap > 0) gaps.push(toMs(openGap));
                openGap = 0;
            } else if (audibleStart !== null) {
                missing++;
                openGap++;
            }
        }
    }
    if (openGap > 0) gaps.push(toMs(openGap));
    assert.notEqual(audibleStart, null, "No audible frames");
    const impairedPackets = record.arrivals.filter(([us]) =>
        us >= 1000 * record.impairment_start_ms && us < 1000 * record.impairment_end_ms);
    const interarrival = record.arrivals.slice(1).map(([us], i) =>
        (us - record.arrivals[i][0]) / 1000).sort((a, b) => a - b);
    const quantile = p => interarrival[Math.ceil(interarrival.length * p) - 1] ?? null;
    return {
        backend: record.backend, workload: record.workload, durationMs: record.duration_ms,
        packets: record.arrivals.length, impairedAudioMs: toMs(impairedPackets.length * record.packet_frames),
        gapsMs: gaps, renderedGapMs: toMs(missing), missingPcmMs: toMs(player.rxMissingFrames),
        underruns: player.underruns, primingMs: toMs(audibleStart), overflows: player.overflows,
        interarrivalMs: { p50: quantile(0.5), p95: quantile(0.95), p99: quantile(0.99), max: interarrival.at(-1) },
    };
}

const prefix = "audio_workload ";
const results = logs.flatMap(log => readFileSync(log, "utf8").split("\n")
    .filter(line => line.startsWith(prefix))
    .map(line => ({ log, ...replay(JSON.parse(line.slice(prefix.length))) })));
assert(results.length, "No decoded socket-arrival records");
console.log(JSON.stringify({
    workletSha256: createHash("sha256").update(source).digest("hex"),
    scope: "Same-process native socket timestamps replayed through the original Worklet on a virtual render clock. Tag audio bypasses decoding and acoustic output.",
    bufferCapMs: 120, results,
}, null, 2));
