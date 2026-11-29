#!/usr/bin/env node
// Offline only. Decode fixture Opus with WebCodecs and run the shipped Worklet
// on Chromium's audio thread using the measured socket-arrival cadence.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [template, ...logs] = process.argv.slice(2);
assert(template && logs.length, "usage: saturn-audio-chromium-replay.mjs TEMPLATE LOG...");
const html = readFileSync(template, "utf8");
const marker = "const WORKLET_SOURCE = " + String.fromCharCode(96);
const start = html.indexOf(marker);
const end = html.indexOf(String.fromCharCode(96) + ";", start + marker.length);
assert(start >= 0 && end > start, "Worklet source missing");
const constants = { CTRL_READ_IDX: 0, CTRL_WRITE_IDX: 1, CTRL_GAIN_IDX: 4,
    CTRL_MUTED_IDX: 5, TX_MIC_BLOCK_SAMPLES: 1024 };
const worklet = html.slice(start + marker.length, end).replace(/\$\{([^}]+)\}/g, (_, key) => {
    assert(key in constants);
    return String(constants[key]);
});
const records = logs.flatMap(log => readFileSync(log, "utf8").split("\n")
    .filter(line => line.startsWith("opus_payload "))
    .map(line => ({ log, ...JSON.parse(line.slice("opus_payload ".length)) })));
assert(records.length, "No captured Opus payloads");

// The wrapper observes the existing Worklet. Its only side effect is one
// summary sent at the end of the six-second render window.
const wrapper = `
const registerNative = registerProcessor;
registerProcessor = (name, Native) => {
    if (name !== "saturn-rx-player") {
        registerNative(name, Native);
        return;
    }
    registerNative(name, class extends Native {
        constructor(options) {
            super(options);
            this.endFrame = options.processorOptions.endFrame;
        }
        process(inputs, outputs) {
            if (currentFrame >= this.endFrame) {
                const priming = this.primingFrames ?? this.bufferHoldFrames;
                this.port.postMessage({ measurement: true, sampleRate,
                    underruns: this.underruns, missingFrames: this.rxMissingFrames,
                    renderedGapFrames: this.rxMissingFrames + this.bufferHoldFrames - priming,
                    primingFrames: priming, overflows: this.overflows,
                    maxQueueFrames: this.maxQueueFrames, renderedUntilFrame: currentFrame });
                return false;
            }
            const keep = super.process(inputs, outputs);
            if (this.phase === "playing" && this.primingFrames === undefined) {
                this.primingFrames = this.bufferHoldFrames;
            }
            return keep;
        }
    });
};
`;

async function runBrowser(records, workletUrl) {
    const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
    async function clockOffset() {
        const observations = [];
        for (let index = 0; index < 9; index++) {
            const begin = performance.now();
            const response = await fetch("/clock", { cache: "no-store" });
            const hostMs = Number(BigInt(await response.text())) / 1e6;
            const end = performance.now();
            observations.push({
                rttMs: end - begin,
                offsetMinMs: hostMs - end,
                offsetMaxMs: hostMs - begin,
            });
        }
        const best = observations.reduce((a, b) => a.rttMs <= b.rttMs ? a : b);
        return { ...best, offsetEstimateMs: (best.offsetMinMs + best.offsetMaxMs) / 2,
            uncertaintyMs: best.rttMs / 2 };
    }
    const clock = await clockOffset();
    const results = [];
    for (const record of records) {
        const ctx = new AudioContext({ sampleRate: 48000 });
        try {
            await ctx.audioWorklet.addModule(workletUrl);
            await ctx.resume();
            const startFrame = Math.ceil((ctx.currentTime + 0.25) * ctx.sampleRate / 128) * 128;
            const audio = new AudioWorkletNode(ctx, "saturn-rx-player", {
                numberOfInputs: 0, numberOfOutputs: 1, outputChannelCount: [2],
                processorOptions: { boundedPlayback: true, endFrame: startFrame + 6 * ctx.sampleRate },
            });
            audio.connect(ctx.destination);
            const report = new Promise(resolve => {
                audio.port.onmessage = event => {
                    if (event.data.measurement) resolve(event.data);
                };
            });
            const timestamps = [];
            const byTimestamp = new Map();
            const errors = [];
            let decoded = 0;
            const decoder = new AudioDecoder({
                error: error => errors.push(String(error)),
                output: data => {
                    const trace = byTimestamp.get(data.timestamp);
                    if (trace) trace.decodedAtMs = performance.now();
                    decoded++;
                    const left = new Float32Array(data.numberOfFrames);
                    const right = new Float32Array(data.numberOfFrames);
                    data.copyTo(left, { planeIndex: 0, format: "f32-planar" });
                    data.copyTo(right, { planeIndex: data.numberOfChannels - 1, format: "f32-planar" });
                    audio.port.postMessage({ type: "audio", left, right,
                        diagnostic: { sequence: trace?.sequence, sentContextMs: ctx.currentTime * 1000 } },
                        [left.buffer, right.buffer]);
                    data.close();
                },
            });
            decoder.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: record.channels });
            const startMs = performance.now() + Math.max(0, startFrame / ctx.sampleRate - ctx.currentTime) * 1000;
            for (const [index, [us, sequence, hex]] of record.packets.entries()) {
                const targetMs = startMs + us / 1000;
                const delay = targetMs - performance.now();
                if (delay > 0) await sleep(delay);
                const at = performance.now();
                const trace = { sequence, scheduledAtMs: targetMs, submittedAtMs: at };
                const timestamp = index * 20000;
                timestamps.push(trace);
                byTimestamp.set(timestamp, trace);
                decoder.decode(new EncodedAudioChunk({ type: "key", timestamp,
                    duration: 20000, data: Uint8Array.fromHex(hex) }));
            }
            await decoder.flush();
            const metrics = await Promise.race([report, sleep(2000).then(() => {
                throw new Error("Worklet did not finish the render window");
            })]);
            decoder.close();
            if (errors.length || decoded === 0) throw new Error(JSON.stringify({ errors, decoded }));
            const toMs = frames => frames * 1000 / metrics.sampleRate;
            results.push({ log: record.log, backend: record.backend, workload: record.workload,
                decoded, submitted: timestamps.length, maxQueueMs: toMs(metrics.maxQueueFrames),
                underruns: metrics.underruns, renderedGapMs: toMs(metrics.renderedGapFrames),
                missingPcmMs: toMs(metrics.missingFrames), primingMs: toMs(metrics.primingFrames),
                overflows: metrics.overflows, timestamps });
        } finally {
            await ctx.close();
        }
    }
    return { scope: "Offline recorded Opus and arrival cadence through Chromium WebCodecs and AudioWorklet",
        clockScope: "Browser performance.now to replay relay host monotonic clock", clock, results };
}

let finish;
const report = new Promise(resolve => { finish = resolve; });
const page = `<!doctype html><script>
(${runBrowser})(${JSON.stringify(records)}, "/worklet.js")
  .then(result => fetch("/result", { method: "POST", body: JSON.stringify(result) }))
  .catch(error => fetch("/result", { method: "POST", body: JSON.stringify({ error: String(error) }) }));
</script>`;
const server = createServer(async (request, response) => {
    if (request.url === "/clock") {
        response.end(String(process.hrtime.bigint()));
    } else if (request.url === "/worklet.js") {
        response.writeHead(200, { "content-type": "text/javascript" }).end(wrapper + worklet);
    } else if (request.url === "/result" && request.method === "POST") {
        const body = [];
        for await (const chunk of request) body.push(chunk);
        response.end();
        finish(JSON.parse(Buffer.concat(body).toString("utf8")));
    } else {
        response.writeHead(200, { "content-type": "text/html" }).end(page);
    }
});
await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
const profile = mkdtempSync(join(tmpdir(), "saturn-audio-chromium-"));
const browser = spawn(process.env.CHROME ?? "google-chrome", [
    "--headless", "--no-sandbox", "--disable-gpu", "--mute-audio", "--disable-dev-shm-usage",
    "--disable-background-networking", "--disable-background-timer-throttling", "--no-first-run",
    "--autoplay-policy=no-user-gesture-required", `--user-data-dir=${profile}`,
    `http://127.0.0.1:${server.address().port}/`,
], { stdio: ["ignore", "ignore", "ignore"] });
let timeout;
try {
    const result = await Promise.race([report,
        new Promise((_, reject) => {
            timeout = setTimeout(() => reject(new Error("Chromium replay timed out")), 10000 + 7500 * records.length);
            browser.once("error", reject);
        })]);
    assert(!result.error, result.error);
    assert(result.results.every(row => row.maxQueueMs === 120 && row.decoded === row.submitted));
    console.log(JSON.stringify(result, null, 2));
} finally {
    clearTimeout(timeout);
    browser.kill("SIGTERM");
    server.close();
    await new Promise(resolve => {
        if (browser.exitCode !== null || browser.signalCode !== null) resolve();
        else browser.once("exit", resolve);
    });
    rmSync(profile, { recursive: true, force: true });
}
