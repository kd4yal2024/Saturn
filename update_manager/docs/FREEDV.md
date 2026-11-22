# FreeDV 700D in Saturn Remote

FreeDV sits under **Mode → Digital → FreeDV**. Connect as the operator to a
Bridge running the managed TX owner. Select USB or DIGU. Both RX and TX need
to pass 600–2400 Hz. A starting passband of 250–3000 Hz gives the modem
room for modest tuning error. Turn off RX notch and noise reduction while
tuning a 700D signal.

- **Start RX** plays decoded speech through the operator browser. The panel
  reports synchronization and Codec2's SNR estimate. You can close the panel
  and keep listening while tuning. **Stop RX** restores ordinary RX audio.
  Switching to an incompatible mode or passband pauses FreeDV and plays
  ordinary receiver audio until you return to a compatible setting.
- To transmit, select **Browser Microphone** and arm TX as usual. Click
  **Transmit FreeDV**, wait for TX, then speak. Pause briefly after the last
  word so the 160 ms speech frames and the 160 ms jitter reserve can play
  out. **Stop TX** and closing
  the panel release TX through the managed owner. The normal radio MOX and
  PTT controls continue to select their ordinary voice paths.
- For a second station or test receiver, explicitly select **700D**. In
  FreeDV GUI, enable the legacy modes if 700D is hidden.

The Bridge loads the system Codec2 runtime. Debian Trixie's package is
`libcodec2-1.2`. Supported library ABIs are `libcodec2.so.1.2` and
`libcodec2.so.1.0`. The panel reports an unavailable runtime without
affecting ordinary radio operation. This implementation calls the upstream
[Codec2 public C API](https://github.com/drowe67/codec2/blob/main/src/freedv_api.h)
and distributes no Codec2 source or library. Codec2's upstream notices and
LGPL license are available in the
[Codec2 repository](https://github.com/drowe67/codec2).

The modem uses the existing WDSP USB/DIGU audio and the normal transmit
authority. Bounded conversion workers perform speech coding and modem
processing. Receive playback preserves the browser's negotiated PCM or
Opus transport. Codec2 700D is the mode available in this implementation.
