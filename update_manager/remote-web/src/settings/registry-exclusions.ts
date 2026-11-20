/**
 * Interactive template controls that deliberately have no registry entry.
 *
 * The registry test requires every interactive element id in the template to be
 * either indexed in the registry or listed here with a reason, so "not indexed"
 * can never be an accident. Stale entries (ids that no longer exist) also fail.
 */

export type NonSettingReason =
  | 'navigation'          // chrome for a menu, sheet, tab strip or modal
  | 'duplicate'           // per-tier or quick-action duplicate of an indexed control
  | 'child-of-indexed';   // parameter inside a control surface that is already indexed

export type NonSettingControl = {
  id: string;
  reason: NonSettingReason;
  /** The indexed entry that covers this control, when it is a duplicate or child. */
  coveredBy?: string;
  note: string;
};

const control = (value: NonSettingControl): NonSettingControl => value;

export const NON_SETTING_CONTROLS: readonly NonSettingControl[] = [
  control({ id: 'ps-reset-panel-layout', reason: 'navigation', note: 'Restores docked PS views and clears their saved window sizes; no radio setting or TX action.' }),
  control({ id: 'ps-two-tone-btn', reason: 'duplicate', coveredBy: 'transmit.twoToneEnable', note: 'PS-tab start/stop uses the same authorized generator action as Setup.' }),
  // Phone overflow menu chrome (Phase 2 component).
  control({ id: 'phone-menu-btn', reason: 'navigation', note: 'Trigger for the phone overflow sheet.' }),
  control({ id: 'phone-menu-back-btn', reason: 'navigation', note: 'Returns from the hosted System view.' }),
  control({ id: 'phone-menu-close-btn', reason: 'navigation', note: 'Closes the phone overflow sheet.' }),
  control({ id: 'phone-menu-status-btn', reason: 'navigation', coveredBy: 'network.status', note: 'Opens the existing operator detail overlay.' }),
  control({ id: 'phone-menu-system-btn', reason: 'navigation', coveredBy: 'about.device', note: 'Hosts the header diagnostics menu inside the sheet.' }),
  control({ id: 'phone-menu-help-btn', reason: 'navigation', coveredBy: 'interface.keyboardShortcuts', note: 'Routes to the shortcut help.' }),
  control({ id: 'phone-menu-phone-btn', reason: 'navigation', coveredBy: 'interface.phoneView', note: 'Routes to the existing Phone view toggle.' }),
  control({ id: 'phone-menu-theme-btn', reason: 'navigation', coveredBy: 'interface.theme', note: 'Routes to the existing theme control.' }),
  control({ id: 'phone-menu-settings-btn', reason: 'navigation', coveredBy: 'shell.settings', note: 'Routes to the existing settings entry point.' }),
  control({ id: 'phone-menu-radio-path-btn', reason: 'navigation', coveredBy: 'radio.antenna', note: 'Routes to the existing radio-path panel.' }),
  control({ id: 'phone-menu-ops-memory-btn', reason: 'navigation', coveredBy: 'memory.operationsTab', note: 'Operations route.' }),
  control({ id: 'phone-menu-ops-audio-btn', reason: 'navigation', coveredBy: 'audio.operationsTab', note: 'Operations route.' }),
  control({ id: 'phone-menu-ops-network-btn', reason: 'navigation', coveredBy: 'network.operationsTab', note: 'Operations route.' }),
  control({ id: 'phone-menu-ops-dsp-btn', reason: 'navigation', coveredBy: 'receive.dspTab', note: 'Operations route.' }),
  control({ id: 'phone-menu-ops-radio-btn', reason: 'navigation', coveredBy: 'radio.operationsTab', note: 'Operations route.' }),
  control({ id: 'phone-menu-ops-log-btn', reason: 'navigation', coveredBy: 'log.liveTrace', note: 'Operations route.' }),
  control({ id: 'phone-menu-ops-rx-measure-btn', reason: 'navigation', coveredBy: 'display.rxMeasure', note: 'Opens the RX Measure tab from the phone menu.' }),
  control({ id: 'system-go-live-btn', reason: 'duplicate', coveredBy: 'network.goLive', note: 'System-menu entry forwards to the original Go Live, Cancel Connect or Cancel Retry handler.' }),

  // Legacy settings shell chrome.
  control({ id: 'setup-menu-btn', reason: 'navigation', coveredBy: 'shell.settings', note: 'Legacy settings trigger.' }),
  control({ id: 'settings-search', reason: 'navigation', coveredBy: 'shell.settings', note: 'Search field for the Settings index.' }),
  control({ id: 'settings-index-return', reason: 'navigation', coveredBy: 'shell.settings', note: 'Returns from an original setup panel to the Settings section index.' }),
  control({ id: 'setup-close-btn', reason: 'navigation', note: 'Closes the legacy settings sheet.' }),
  control({ id: 'setup-tab-profiles', reason: 'navigation', coveredBy: 'radio.profileSelect', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-tab-display', reason: 'navigation', coveredBy: 'display.view', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-tab-dsp', reason: 'navigation', coveredBy: 'receive.nr', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-tab-tx', reason: 'navigation', coveredBy: 'transmit.audioSource', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-tab-network', reason: 'navigation', coveredBy: 'network.wsUrl', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-tab-audio', reason: 'navigation', coveredBy: 'audio.inputSelect', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-tab-advanced', reason: 'navigation', coveredBy: 'radio.sampleRate', note: 'Section tab in the legacy sheet.' }),
  control({ id: 'setup-dsp-tab-nr', reason: 'navigation', coveredBy: 'receive.nr', note: 'Sub-tab inside the DSP section.' }),
  control({ id: 'setup-dsp-tab-anf', reason: 'navigation', coveredBy: 'receive.anf', note: 'Sub-tab inside the DSP section.' }),
  control({ id: 'setup-dsp-tab-eq', reason: 'navigation', coveredBy: 'receive.rxEq', note: 'Sub-tab inside the DSP section.' }),
  control({ id: 'setup-audio-open-rx-btn', reason: 'navigation', coveredBy: 'receive.startStop', note: 'Opens the receive audio panel.' }),
  control({ id: 'setup-audio-open-tx-btn', reason: 'navigation', coveredBy: 'transmit.audioSource', note: 'Opens the transmit audio panel.' }),

  // Modal chrome.
  control({ id: 'operations-close-btn', reason: 'navigation', coveredBy: 'shell.operationsDrawer', note: 'Closes the operations drawer.' }),
  control({ id: 'operations-audio-close-btn', reason: 'navigation', coveredBy: 'audio.scope', note: 'Collapses the audio scope panel.' }),
  control({ id: 'operator-detail-close-btn', reason: 'navigation', coveredBy: 'network.status', note: 'Closes the operator detail overlay.' }),
  control({ id: 'operator-detail-copy-rx-btn', reason: 'duplicate', coveredBy: 'network.diagnostics', note: 'Copies the same operator log as the diagnostics button.' }),
  control({ id: 'shortcut-close-btn', reason: 'navigation', coveredBy: 'interface.keyboardShortcuts', note: 'Closes the shortcut help overlay.' }),
  control({ id: 'freq-entry-cancel-btn', reason: 'navigation', coveredBy: 'radio.keypad', note: 'Cancels direct frequency entry.' }),

  // Per-tier and quick-action duplicates of indexed controls.
  control({ id: 'vfo-mode-tag', reason: 'duplicate', coveredBy: 'radio.mode', note: 'VFO mode shortcut for the mode grid.' }),
  control({ id: 'vfo-band-tag', reason: 'duplicate', coveredBy: 'radio.band', note: 'VFO band shortcut for the band grid.' }),
  control({ id: 'mode-tab-phone', reason: 'navigation', coveredBy: 'radio.mode', note: 'Shows the Phone mode choices.' }),
  control({ id: 'mode-tab-digital', reason: 'navigation', coveredBy: 'radio.mode', note: 'Shows the Digital mode choices and SSTV.' }),
  control({ id: 'freedv-close', reason: 'navigation', coveredBy: 'radio.freedv', note: 'Closes the FreeDV panel.' }),
  control({ id: 'freedv-listen', reason: 'child-of-indexed', coveredBy: 'radio.freedv', note: 'Starts or stops decoded FreeDV audio.' }),
  control({ id: 'freedv-ptt', reason: 'child-of-indexed', coveredBy: 'radio.freedv', note: 'Starts or stops FreeDV transmission.' }),
  control({ id: 'sstv-close', reason: 'navigation', coveredBy: 'radio.sstv', note: 'Closes the SSTV panel.' }),
  control({ id: 'sstv-listen', reason: 'child-of-indexed', coveredBy: 'radio.sstv', note: 'Starts or stops the SSTV decoder.' }),
  control({ id: 'sstv-save', reason: 'child-of-indexed', coveredBy: 'radio.sstv', note: 'Saves a received image.' }),
  control({ id: 'sstv-file', reason: 'child-of-indexed', coveredBy: 'radio.sstv', note: 'Chooses the image to prepare.' }),
  control({ id: 'sstv-prepare', reason: 'child-of-indexed', coveredBy: 'radio.sstv', note: 'Prepares the image waveform on the Bridge.' }),
  control({ id: 'sstv-transmit', reason: 'child-of-indexed', coveredBy: 'radio.sstv', note: 'Requests the prepared image transmission.' }),
  control({ id: 'sstv-stop', reason: 'child-of-indexed', coveredBy: 'radio.sstv', note: 'Releases the SSTV transmission.' }),
  control({ id: 'band-tab-ham', reason: 'duplicate', coveredBy: 'radio.bandGroup', note: 'Selects the Ham HF band buttons.' }),
  control({ id: 'band-tab-swl', reason: 'duplicate', coveredBy: 'radio.bandGroup', note: 'Selects the SWL band buttons.' }),
  control({ id: 'vfo-antenna-pill', reason: 'duplicate', coveredBy: 'radio.antenna', note: 'VFO antenna shortcut for the radio path select.' }),
  control({ id: 'rx-att-quick-btn', reason: 'duplicate', coveredBy: 'radio.attenuator', note: 'VFO-line shortcut for the same attenuator value.' }),
  control({ id: 'mobile-att-btn', reason: 'duplicate', coveredBy: 'radio.attenuator', note: 'Phone-view quick action.' }),
  control({ id: 'mobile-nr-btn', reason: 'duplicate', coveredBy: 'receive.nr', note: 'Phone-view quick action.' }),
  control({ id: 'mobile-anf-btn', reason: 'duplicate', coveredBy: 'receive.anf', note: 'Phone-view quick action.' }),
  control({ id: 'mobile-filter-btn', reason: 'duplicate', coveredBy: 'receive.filterLow', note: 'Phone-view quick action for the RX filter.' }),
  control({ id: 'mobile-wake-lock-btn', reason: 'duplicate', coveredBy: 'display.wakeLockAction', note: 'Phone-view quick action for the wake lock.' }),

  // Parameters inside control surfaces that are already indexed.
  control({ id: 'managed-pcm-select', reason: 'child-of-indexed', coveredBy: 'transmit.puresignal', note: 'Non-persisted offline-review TX owner selection; change only disconnected.' }),
  control({ id: 'band-more-btn', reason: 'child-of-indexed', coveredBy: 'radio.band', note: 'Reveals the remaining band choices on narrow tiers.' }),
  control({ id: 'mode-more-btn', reason: 'child-of-indexed', coveredBy: 'radio.mode', note: 'Reveals the remaining mode choices on narrow tiers.' }),
  control({ id: 'two-tone-freq1', reason: 'child-of-indexed', coveredBy: 'transmit.twoToneEnable', note: 'Two-tone generator parameter.' }),
  control({ id: 'two-tone-freq2', reason: 'child-of-indexed', coveredBy: 'transmit.twoToneEnable', note: 'Two-tone generator parameter.' }),
  control({ id: 'two-tone-level', reason: 'child-of-indexed', coveredBy: 'transmit.twoToneEnable', note: 'Two-tone generator parameter.' }),
  control({ id: 'two-tone-delay', reason: 'child-of-indexed', coveredBy: 'transmit.twoToneEnable', note: 'Two-tone generator parameter.' }),
  control({ id: 'two-tone-invert-lsb', reason: 'child-of-indexed', coveredBy: 'transmit.twoToneEnable', note: 'Two-tone generator parameter.' }),
  control({ id: 'setup-ps-duration-ms', reason: 'child-of-indexed', coveredBy: 'transmit.psMeasure', note: 'Host-bounded measurement duration, never persisted as authorization.' }),
  control({ id: 'setup-ps-commanded-watts', reason: 'child-of-indexed', coveredBy: 'transmit.psMeasure', note: 'Host-ceiling-bounded commanded measurement power; applied receipt and owner commit required. Not measured RF power.' }),
  control({ id: 'setup-ps-measurement-kind', reason: 'child-of-indexed', coveredBy: 'transmit.psMeasure', note: 'Explicit negotiated diagnostic stimulus; never calibration or RF authorization.' }),
  control({ id: 'setup-ps-attended', reason: 'child-of-indexed', coveredBy: 'transmit.psMeasure', note: 'Fresh attended confirmation consumed by one action.' }),
  control({ id: 'setup-ps-measure-stop', reason: 'child-of-indexed', coveredBy: 'transmit.psMeasure', note: 'Immediate local inhibition and host stop request, not a cleanup receipt.' }),
  control({ id: 'rx-spectrum-duration', reason: 'child-of-indexed', coveredBy: 'display.rxMeasure', note: 'Duration for an RX spectrum capture.' }),
  control({ id: 'rx-spectrum-start-btn', reason: 'child-of-indexed', coveredBy: 'display.rxMeasure', note: 'Starts the RX spectrum capture.' }),
  control({ id: 'rx-spectrum-download-btn', reason: 'child-of-indexed', coveredBy: 'display.rxMeasure', note: 'Downloads the completed RX spectrum capture.' }),
  control({ id: 'rx-spectrum-baseline-file', reason: 'child-of-indexed', coveredBy: 'display.rxMeasure', note: 'Baseline capture file for comparison.' }),
  control({ id: 'rx-spectrum-candidate-file', reason: 'child-of-indexed', coveredBy: 'display.rxMeasure', note: 'Candidate capture file for comparison.' }),
  control({ id: 'rx-spectrum-compare-btn', reason: 'child-of-indexed', coveredBy: 'display.rxMeasure', note: 'Compares two RX spectrum captures.' }),
];

export const NON_SETTING_CONTROL_IDS: ReadonlyMap<string, NonSettingControl> = new Map(
  NON_SETTING_CONTROLS.map((item) => [item.id, item]),
);
