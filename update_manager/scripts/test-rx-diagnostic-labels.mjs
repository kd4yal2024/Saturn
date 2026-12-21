// Run against the source templates or a staged G2 webroot.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { join } from "node:path";
import { runInNewContext } from "node:vm";

const root = process.argv[2] || fileURLToPath(new URL("../templates/", import.meta.url));
function between(file, start, end) {
  const html = readFileSync(join(root, file), "utf8");
  const from = html.indexOf("function " + start + "(");
  const to = html.indexOf("function " + end + "(", from);
  assert.ok(from >= 0 && to > from);
  return html.slice(from, to);
}

const status = between("p23test.html", "formatXdmaSummary", "buildBridgeDiagSnapshot");
const snapshot = {
  tx_owner: "shared", rf_safe: null, status: "review-only",
  metrics: { tx_keyed: false }, shared_host: { rx_iq_pairs: 169189352 },
  shared_acquisition: { counters: { dma_reads: 371764 } },
};
const xdma = {
  backend: { active: "xdma", shared_receive_ready: true, direct_operational: false },
  operational: { snapshot, present: true, age_ms: 854 },
};
const render = () => runInNewContext(status + "\nformatXdmaSummary(xdma) + renderXdmaDashboard(xdma)", {
  xdma, metricCard: (...args) => args.join("|") + "\n",
});
assert.match(render(), /Active backend xdma/);
assert.match(render(), /RX Data Plane\|Receiving\|169189352 IQ pairs \| 371764 DMA reads/);
assert.match(render(), /RF Safety\|Unverified/);
xdma.backend.shared_receive_ready = false;
assert.doesNotMatch(render(), /RX Data Plane\|Receiving/);
xdma.backend.guarded_receive_ready = true;
assert.match(render(), /RX Data Plane\|Receiving/);
assert.match(render(), /RF Safety\|Unverified/);
xdma.backend = { direct_operational: true };
xdma.operational.snapshot = { rf_safe: true, metrics: { tx_capable: true, iq_pairs: 123, dma_reads: 5 } };
assert.match(render(), /RF Safety\|Receive-safe/);
assert.match(render(), /123 IQ pairs \| 5 DMA reads/);

const audio = between("saturn-remote-next.html", "audioProfileLabel", "browserOutputLatencyMs");
const state = { audioSampleRate: 48000, audioChannels: 2, audioWorkletMode: "msg", audioCtx: { sampleRate: 48000 } };
const rxAudioCodecSession = { accepted: "opus" };
const label = () => runInNewContext(audio + "\naudioProfileLabel()", { state, rxAudioCodecSession });
assert.equal(label(), "RX Opus 48 kHz stereo / Playback PCM F32 48 kHz / Worklet");
rxAudioCodecSession.accepted = "pcm";
Object.assign(state, { audioSampleRate: 12000, audioChannels: 1, audioWorkletMode: "sab" });
state.audioCtx.sampleRate = 44100;
assert.equal(label(), "RX PCM F32 12 kHz mono / Playback PCM F32 44.1 kHz / SAB");
state.audioCtx = null;
state.audioWorkletMode = null;
assert.equal(label(), "RX PCM F32 12 kHz mono / Playback PCM F32 / Legacy");
console.log("PASS shared, unavailable, guarded and legacy RX dashboard states, Opus, PCM, playback rates and fallback");
