# Scoped RX audio incident capture

This capture connects the managed Bridge RX trace, browser packet recorder and
AudioWorklet underrun episodes. It records bounded timing metadata, without
changing playback, the existing 120 ms queue cap, or radio controls. It is
disabled by default. The first implementation covers the postMessage Worklet
path for PCM and Opus; SAB and legacy BufferSource playback are not supported.

## Collect a capture

Use a separately approved test instance with the managed-puresignal build and
its matching rebuilt browser bundle. Configure these environment variables for
that instance before starting it through its existing deployment procedure:

```text
SATURN_RX_AUDIO_TRACE_DIR=/absolute/existing/writable/capture-directory
SATURN_RX_AUDIO_TRACE_MODE=browser
```

The directory must already exist and be writable by the Bridge service account.
No diagnostic command creates directories, installs files or enables tracing.
`browser` mode keeps a rolling host ring through early host-side incidents until
a browser incident requests a seal. The default `automatic` mode retains the
host-side incident trigger. Any other mode value is rejected when tracing is
enabled. Clear both variables to return to the default disabled state.

Open the matching remote page with `rx_audio_trace=1` in its query string. Keep
the normal postMessage playback path and a stable RX connection. Capture
requests use the control lane of an established split session, or the existing
legacy socket. The Bridge accepts them only from trusted loopback/proxy clients
with active, timing-enabled RX audio. A receive-only viewer remains eligible;
capture does not grant operator or transmit permissions.

After three seconds in the same capture generation and at least two accepted
clock probes, an observed Worklet episode with missing frames requests a host
seal. The host retains at most 512 further events and seals within 500 ms,
including when audio has stopped. Its exporter checks every 40 ms; scheduling
and file I/O can add time. The reply `scheduled` acknowledges the request,
not successful file creation. `ring_sealed` means the one-shot ring already
sealed. Check the actual file and any export error in the Bridge log.

The exporter creates a new, uniquely named file:

```text
rx-audio-<trace_id>-<backend>.json
```

Immediately after the incident, use **Copy Network Diagnostics** and save the
complete copied text. It includes the bounded browser recorder and capture
snapshot. Keep the original host JSON and browser text together. A host ring is
one-shot per managed trace session; a second incident needs a fresh trace session
through the test instance's ordinary lifecycle. This guide does not authorize a
restart or an operation on an operating radio.

## Identity and clock contract

Host schema `saturn-rx-audio-host-v2` uses monotonic microseconds from the RX
trace's own origin. It does not reuse the PureSignal companion nanosecond clock.
Each relevant host event carries media client ID, codec generation, stream epoch
and owner epoch. Probe replies also identify the control client and requesting
client. Per-client sequence numbers are joined only inside this complete scope.

The browser sends a probe every 500 ms. The host permits at most one probe per
250 ms and one seal request per five seconds per requesting client. Each probe
contains B1 (browser request), H2 (host handler entry), H3 (before response
queueing) and B4 (browser handler entry). H3 is not a socket write or wire
timestamp. The analyzer uses inequalities from both directions and does not
assume symmetric paths or half a round trip.

Reconnect, codec, Worklet and AudioContext changes start separate browser
segments and invalidate pending requests. The first confirmed host scope and
every subsequent host-scope change start a new packet generation at B4. The
discovering probe remains available only for clock calibration; packets before
that boundary cannot inherit the newly observed identity. Opus preserves the
scope captured at submission through asynchronous decoder output.
An incident can request a seal only when its frozen prehistory belongs to the
current capture generation. A still-active old episode or delayed telemetry
cannot seal a newly bound trace after a scope change.

AudioContext anchors bracket a `currentTime` read with two `performance.now()`
reads. Suspension events and backward clocks reset the segment. These brackets
still need explicit timer precision, render-quantum and clock-drift allowances.
They describe rendering time, not a microphone measurement of acoustic output.

The host ring holds at most 4,096 events. Browser capture retains at most four
segments, 128 probes and 128 context anchors per segment, eight pending requests
and eight incidents per segment. Existing Worklet histories remain bounded.
Host contention drops and browser discarded replies/history eviction are
reported. Missing diagnostic events do not prove missing transmitted audio.

## Analyze the original evidence

Run `FPGA/lab/scripts/saturn-audio-analyze-capture.py` with the host file and
saved browser text. Supply justified bounds for the test environment; the tool
deliberately has no guessed precision or drift defaults:

```text
python3 FPGA/lab/scripts/saturn-audio-analyze-capture.py HOST.json BROWSER.txt
  --browser-timestamp-error-us VALUE
  --host-timestamp-error-us VALUE
  --context-timestamp-error-us VALUE
  --max-relative-drift-ppm VALUE
  --max-context-drift-ppm VALUE
  --max-probe-distance-us VALUE
  --output ANALYSIS.json
```

Enter this as one shell command or use normal shell continuations. The context
error must cover at least 128 audio frames at the recorded sample rate, plus any
additional timer precision uncertainty. Drift bounds are separate for host to
browser and AudioContext to browser. Record how these assumptions were obtained.
When more than one incident segment matches the trace, add `--generation N`.

The analyzer refuses mixed identities, ambiguous sequence reuse, conflicting
clock bounds, insufficient coverage, a non-running context, and packet histories
crossing a generation boundary. It cross-checks retained host `clock_probe`
events against the corresponding browser nonce and H2/H3 values. Probes whose
events rotated out or were dropped remain usable as protocol observations, and
their count is reported separately.

The output hashes both raw inputs and reports signed bounds for browser arrival
minus local host write completion, with independent uncertainty on the packet
timestamp, probe timestamps and host write timestamp. This interval may be
negative and is not network latency. The browser's existing `arrivedAtMs` sample
is taken in its audio handler after packet parsing and before asynchronous Opus
decoding; it is not a network-stack timestamp. The tool does not automatically assign a
cause, close the historical issue, or promote a release gate.

## Offline verification

From the repository root, Node 24 and Python 3 can run the dependency-free
capture checks:

```sh
node --test update_manager/remote-web/tests/node/rx-trace-capture.node.mjs
python3 tests/test-rx-audio-capture.py -v
python3 tests/test-saturn-remote-validate.py UnitTests -v
node update_manager/remote-web/scripts/check-template-seam.mjs
```

The Node suite executes the controller, actual template Worklet code, and actual
Opus submission/output functions with controlled clocks and decoder fixtures.
The analyzer suite checks synthetic known timing bounds and invalid evidence.
Neither constitutes a physical listening or endurance result.

Rust unit and client-integration tests are included in `rx_audio_trace.rs` and
`tci/rx_capture.rs`. They still require execution with the project's recorded
Rust toolchain, locked dependencies and supported native/stub fixture setup.
Run the normal Rust format, build and test gates and browser typecheck/bundle
gates before deployment; the diagnostic tests do not replace those gates.
