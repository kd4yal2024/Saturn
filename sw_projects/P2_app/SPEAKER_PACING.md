# P2 speaker pacing trial

The G2 receives 750 stereo frames per second at 48 kHz. A frame contains
64 stereo samples or 32 FIFO words. Reads of the legacy FIFO status clear
the latched empty indication. Only the incoming speaker worker reads that
register. The status packet keeps its existing sample field and error bit.
The worker publishes the estimated monotonic drain time after FIFO reads
and successful writes. The status path derives remaining samples from that
deadline, rounded up, without device reads. The extended FPGA occupancy
snapshot is still available as a separate measurement.

## Refill decisions

* At 12 words or less (500 microseconds), allow a fresh single packet to
  go directly to DMA once. A 250 microsecond poll plus scheduling and write
  time might otherwise outlast the FIFO. Rearm after observing four frames
  in hardware, at startup, on controller change or after a stream stall.
* The usual four-frame emergency threshold keeps its 750 microsecond age
  cap. A delayed accepted delivery over 4 ms raises the threshold for
  earlier batching to cover the delay plus one frame, at most eight.
  In this extra band submit two frames together or flush after 1.75 ms.
  Remove one extra frame per quiet 125 ms. At 20 ms the existing stall
  recovery takes precedence. A stream restart forgets delivery history.
* This moves available audio forward. It cannot replace a missing packet.
  No extra silence, playback hold, resampling or larger software queue is
  part of this policy. Timing reflects software delivery and includes
  scheduler effects and receive batches.
* Set SATURN_P2_ADAPTIVE_SPEAKER=0 before startup to compare with a fixed
  threshold. SATURN_P2_SPEAKER_CPU optionally selects one logical CPU in
  the original service affinity mask. It only changes the speaker thread.
  The default preserves the shared RT profile. Invalid CPU selections leave
  that profile in effect. This is affinity, without exclusive CPU isolation.

## Measurement

Use make test in sw_projects/P2_app. In a matched run compare the same
client, route, sample rate and buffers. Capture the PID and absolute counters
before and after. Discard intervals spanning a restart. The counters
speaker_early_refills, speaker_reserve_raises and speaker_delivery_over_4ms
describe actions and user-space intervals. The gauges.speaker_pacing_diagnostics.reserve
object includes the current threshold, adaptive flag and eight most recent
observations in time order. Timing is monotonic. The previous DMA duration
precedes the incident. Frames written refer to the observation iteration.
An empty software queue may now be observed before the next delivery.
Older builds could clear the latch in the status thread. Avoid interpreting
changes in the observed count alone as changes in lost audio. Record audible
gaps separately, CPU, DMA write rate and IQ errors. Keep the speaker-only
placement comparison separate from changing the buffering policy.
