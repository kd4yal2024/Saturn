import { SstvPanel } from './radio/sstv-panel';
import { PanadapterBandGuide } from './display/band-guide';
import { PaCalibrationPanel, paCalibrationCommand } from './settings/pa-calibration';
import { TxPowerDraft } from './settings/tx-power';
import { DisplayFftProducer } from './display/fft-producer';
import { planDisplayIqWindow } from './display/iq-window';
import { SettingsWorkbench } from './settings/workbench';
import tokenCss from '../styles/tokens.css?inline';
import primitiveCss from '../styles/primitives.css?inline';
import layoutCss from '../styles/layout.css?inline';
import panelsCss from '../styles/panels.css?inline';
import receiveCss from '../styles/receive.css?inline';
import settingsCss from '../styles/settings.css?inline';
import { SETTINGS_REGISTRY, SETTINGS_SECTIONS } from './settings/registry';
import { searchSettings } from './settings/search';
import {
  LAYOUT_TIERS,
  LAYOUT_SAFETY_PINNED_IDS,
  defaultLayout,
  loadLayout,
  saveLayout,
  pinItem,
  unpinItem,
  reorderToolbar,
} from './settings/layout';
import iconSprite from '../assets/icons/sprite.svg?raw';
import plexLicense from '../assets/fonts/OFL.txt?raw';
import iconLicense from '../assets/icons/LICENSE.txt?raw';
import { cleanupNormalized, waterfallCleanupNormalized } from './dsp/display-cleanup';
import { SpectrumHistory } from './dsp/spectrum-history';
import { TerrainRenderer } from './render/terrain';
import { normalizeTerrain, referenceColor, fitTerrainRange } from './settings/terrain';



import {
  normalizeBandMemory,
  clampSampleRateHz,
  clampRxAdc,
  clampRxAntenna,
  clampRxVolumeDb,
  normalizeNrMode,
  clampRxNoiseReductionLevel,
  normalizeNr2GainMethod,
  normalizeNr2NpeMethod,
  normalizeWbfmDeemphasis,
  clampTxPhaseRotatorCornerHz,
  clampPureSignalAttenuationDb,
  normalizeNbMode,
  clampRxNbThreshold,
  normalizeAgcMode,
  clampAgcGain,
  clampDspTapCount,
  clampDspDelay,
  clampDspGain,
  clampDspLeakage,
  clampTxDriveWatts,
  clampTxMicGainDb,
  normalizeTxMeterMode,
  clampTwoToneFreqHz,
  clampTwoToneLevelDb,
  clampTwoToneDelayMs,
  clampTxDexpThresholdDb,
  clampTxDexpExpansionDb,
  clampTxSpeechProcessorGainDb,
  clampEqGainDb,
  sanitizeEqBands,
  sanitizeCfcBands,
  clampDisplayDb,
  clampSpectrumAverage,
  clampWaterfallSpeed,
  clampWaterfallContrast,
  normalizeWaterfallPalette,
  normalizeSpectrumTraceColor,
  clampSpectrumVisualEffect,
  sanitizePhonePanels,
} from './settings/normalize';
import { parseTciText } from './tci/parser';
import { applyTciText } from './tci/apply';
import { satpTxBlockReason, txUsesBrowserMic } from './audio/satp';
import { decodeAudioFrame } from './transport/rx-frame';
import {
  parseRxOpusPacket,
  probeRxOpusDecoder,
  createRxAudioCodecSession,
  createRxOpusPendingQueue,
  copyRxOpusAudio,
  rxOpusBacklogAction,
  rxOpusMalformedAction,
  rxOpusStalled,
  RX_OPUS_FRAME_DURATION_US,
} from './audio/rx-opus';
import {
  SPECTRUM_DISPLAY_IQ_COMMAND,
  SPECTRUM_FFT_MAX,
  SPECTRUM_FFT_AUTOMATIC_MAX,
  clampSpectrumRequestIntervalMs,
  SPECTRUM_ROW_STREAM_TYPE,
  clampSpectrumFftSize,
  dequantizeSpectrumRow,
  parseDisplayEcho,
  parseSpectrumRowHeader,
  spectrumCapsAdvertised,
  spectrumDisplayAckCommand,
  spectrumDisplayCommand,
  spectrumRowSequence,
} from './transport/spectrum-row';


import {
  buildTxMicPcmS16Frame,
  decideTxMicSend,
  detectTxCodecCapabilities,
  txMicByteRateBytesPerSecond,
} from './transport/tx-uplink';
import {
  TX_OPUS_OVERRIDE_LEGACY_STORAGE_KEY,
  TX_OPUS_OVERRIDE_STORAGE_KEY,
  createTxOpusAudioDataFromFloat32,
  createTxOpusFrameProducer,
  txOpusCodecForAccepted,
  txOpusProfileForCodec,
  txOpusRuntimeOverrideEnabled,
} from './audio/tx-opus-encoder';

import { createLegacySocketAdapter } from './transport/legacy-socket-adapter';
import { ManagedPcmSession, managedSettingsMessage } from './transport/managed-pcm';
import { HardwarePttSession } from './transport/hardware-ptt';
import { TxPathNegotiator } from './transport/tx-path';
import { microphoneManagedCapture } from './audio/managed-pcm-capture';
import { twoToneManagedCapture } from './audio/managed-two-tone';
import { PureSignalReports, pureSignalTestView } from './puresignal/test-view';
import { mountSignalMonitor } from './puresignal/signal-monitor';
import { mountPsHealthMonitor } from './puresignal/health-monitor';
import { resetPanelLayouts } from './puresignal/panel-layout';
import { RfMonitorState, mountRfMonitor } from './puresignal/rf-monitor';
import {CorrectionMonitorState,mountCorrectionMonitor} from './puresignal/correction-monitor';
import { createReconnectSupervisor } from './transport/reconnect-supervisor';
import {
  SPLIT_TRANSPORT_LEGACY_STORAGE_KEY,
  SPLIT_TRANSPORT_STORAGE_KEY,
  createSplitSessionId,
  splitTransportEnabled,
} from './transport/transport-mode';
import {
  HAM_BAND_EDGES_HZ,
  bandEdgesForPanel,
  normalizeBandGroup,
  bandKeyForFrequency,
  effectiveIqSampleRate,
  adcLabel,
  antennaLabel,
  normalizeStreamMode,
  noiseReductionLabel,
  describeMicCaptureError,
} from './radio/band';
import {
  normalizeDemodMode,
  clampDemodMode,
  isNegativePassbandMode,
  isSymmetricPassbandMode,
  clampFilterLowHz,
  clampFilterHighHz,
  signedPassbandFromUiCuts,
  shiftedSignedPassbandFromUiCuts,
  decomposeSignedPassbandWithShift,
  defaultFilterCutsForMode,
  uiCutsFromSignedPassband,
  clickTuneCarrierOffsetHz,
} from './radio/passband';
import {
  formatFrequencyMarkup,
  snapTuneFrequencyHz,
  formatFrequencyPlain,
  safeFiniteNumber,
  safeFixed,
} from './radio/frequency';
import { anrPreset, anfPreset } from './radio/dsp-presets';
import {
  buildRxFilterBandCommand,
  buildTxFilterBandCommand,
  buildAnrCommands,
  buildAnfCommands,
  buildTwoToneCommands,
  buildAllRadioPrefsCommands,
  buildTxCodecCapsCommand,
} from './tci/commands';
import {
  AdaptivePlaybackRateController,
  prepareAudioForPlayback,
} from './audio/resample';
import { buildAudioScopeSnapshot } from './audio/scope';
import { RxTraceCapture } from './audio/rx-trace-capture';
import {
  audioFramesToMilliseconds,
  formatRxLatencyDiagnostic,
  rxAudioArrivalJitterMs,
  summarizeRxAudioJitter,
} from './audio/rx-telemetry';
import {
  buildRxAudioStartCommand,
  rxAudioTransportProfile,
} from './audio/rx-profile';
import {
  buildTxAudioProfileCommands,
  voodoo38kTxAudioProfile,
} from './audio/tx-audio-profile';
import { volumeAmplitudeFromDb } from './audio/constants';
import { FftProcessor } from './dsp/fft';
import { acceptsTxDisplayFrame, txDisplayStatus, latestTxDisplayWindow } from './dsp/tx-display';
import { RxSpectrumAccumulator, compareRxSpectrumCaptures, rxSpectrumSettingsMatch } from './dsp/rx-spectrum-measure';
import {
  detectPeakInPassband,
  emptyPeakAssistTrackingState,
  trackPeakAssist,
} from './dsp/peak-assist';
import {
  lerp,
  moveToward,
  smoothToward,
  svgArcPath,
  dbmToSmDeg,
  formatSignalStrength,
  linearLevelToDbfs,
  instrumentOperatingState,
  auxDeg,
  txPowerToAuxDeg,
  swrToAuxDeg,
  normalizeInstrumentMeterMode,
  instrumentMeterDegrees,
  SM_CX,
  SM_CY,
  SM_R,
  SM_START,
  SM_END,
  SM_S9_DEG,
  AX_CX,
  AX_CY,
  AX_R,
  AX_START,
  AX_END,
  AX_SPAN,
  MULTI_START,
  MULTI_END,
  SMETER_ATTACK_MS,
  SMETER_RELEASE_MS,
  SMETER_PEAK_HOLD_MS,
  SMETER_PEAK_DROP_PER_SEC,
  TX_POWER_ATTACK_PER_SEC,
  TX_POWER_RELEASE_PER_SEC,
  TX_POWER_PEAK_HOLD_MS,
  TX_POWER_PEAK_DROP_PER_SEC,
  SWR_ATTACK_PER_SEC,
  SWR_RELEASE_PER_SEC,
} from './ui/meter-math';
import {
  displaySpanHz,
  displayPercentForOffsetHz,
  frequencyScaleTicks,
  visibleBinsForDisplay,
  shiftBinsHorizontally,
  smoothSpectrumTrace,
  smoothWaterfallBins,
  bandEdgesInView,
  autoRangeFromBins,
} from './dsp/display';
import { createAppState } from './state/app-state';
import {
  normalizeRadioControlContext,
  radioControlContextForTarget,
} from './ui/control-context';
import {
  txActionAvailability,
  txControlPresentationState,
  txVisualState,
  TX_VISUAL_STATE_BADGE_TEXT,
  TX_VISUAL_STATE_ANNOUNCEMENT,
} from './ui/tx-presentation';
import {
  normalizeOperationsDrawerTarget,
  restoreOperationsDrawerSelection,
  selectOperationsDrawerTarget,
} from './ui/operations-drawer';
import {
  adjacentSetupPanelId,
  normalizeSetupPanelId,
} from './ui/setup-navigation';
import {
  clampSpectrumWaterfallRatio,
  nextPhoneSpectrumMode,
  normalizePhoneSpectrumMode,
  phoneSpectrumRatio,
  spectrumWaterfallRatioFromPointer,
} from './ui/display-layout';
import { radioPrefsFromState, displayPrefsFromState } from './state/prefs-from-state';
import { buildPerfSnapshot, buildPerfSummary } from './state/perf-snapshot';
import {
  applyRadioPrefsToState,
  applyDisplayPrefsToState,
  normalizeAppStateInPlace,
} from './state/apply-prefs';
import { preferredResponsiveLayout } from './ui/responsive-layout';

const api = {
  SstvPanel,
  SettingsWorkbench,
  DisplayFftProducer,
  planDisplayIqWindow,
  mountSignalMonitor,
  PureSignalReports,
  pureSignalTestView,
  SpectrumHistory, TerrainRenderer, cleanupNormalized, waterfallCleanupNormalized, normalizeTerrain, referenceColor, fitTerrainRange,
  // Controller / runtime

  // TCI parsing
  parseTciText,
  applyTciText,
  satpTxBlockReason,
  txUsesBrowserMic,

  // TCI command builders
  buildRxFilterBandCommand,
  buildTxFilterBandCommand,
  buildAnrCommands,
  buildAnfCommands,
  buildTwoToneCommands,
  buildAllRadioPrefsCommands,
  buildTxCodecCapsCommand,

  // Transport
  decodeAudioFrame,
  parseRxOpusPacket,
  probeRxOpusDecoder,
  createRxAudioCodecSession,
  createRxOpusPendingQueue,
  copyRxOpusAudio,
  rxOpusBacklogAction,
  rxOpusMalformedAction,
  rxOpusStalled,
  RX_OPUS_FRAME_DURATION_US,
  buildTxMicPcmS16Frame,
  decideTxMicSend,
  detectTxCodecCapabilities,
  createTxOpusAudioDataFromFloat32,
  createTxOpusFrameProducer,
  txOpusCodecForAccepted,
  txOpusProfileForCodec,
  txOpusRuntimeOverrideEnabled,
  txMicByteRateBytesPerSecond,
  TX_OPUS_OVERRIDE_LEGACY_STORAGE_KEY,
  TX_OPUS_OVERRIDE_STORAGE_KEY,
  createReconnectSupervisor,
  createLegacySocketAdapter,
  ManagedPcmSession,
  HardwarePttSession,
  TxPathNegotiator,
  managedSettingsMessage,
  microphoneManagedCapture,
  twoToneManagedCapture,
  SPLIT_TRANSPORT_LEGACY_STORAGE_KEY,
  SPLIT_TRANSPORT_STORAGE_KEY,
  createSplitSessionId,
  splitTransportEnabled,
  SPECTRUM_ROW_STREAM_TYPE,
  SPECTRUM_FFT_MAX,
  SPECTRUM_FFT_AUTOMATIC_MAX,
  clampSpectrumRequestIntervalMs,
  SPECTRUM_DISPLAY_IQ_COMMAND,
  clampSpectrumFftSize,
  spectrumDisplayCommand,
  spectrumDisplayAckCommand,
  spectrumCapsAdvertised,
  parseDisplayEcho,
  parseSpectrumRowHeader,
  spectrumRowSequence,
  dequantizeSpectrumRow,

  // Radio
  PanadapterBandGuide,
  HAM_BAND_EDGES_HZ,
  bandEdgesForPanel,
  normalizeBandGroup,
  bandKeyForFrequency,
  effectiveIqSampleRate,
  adcLabel,
  antennaLabel,
  normalizeStreamMode,
  noiseReductionLabel,
  describeMicCaptureError,
  normalizeDemodMode,
  clampDemodMode,
  isNegativePassbandMode,
  isSymmetricPassbandMode,
  clampFilterLowHz,
  clampFilterHighHz,
  signedPassbandFromUiCuts,
  shiftedSignedPassbandFromUiCuts,
  decomposeSignedPassbandWithShift,
  uiCutsFromSignedPassband,
  clickTuneCarrierOffsetHz,
  defaultFilterCutsForMode,
  formatFrequencyMarkup,
  formatFrequencyPlain,
  snapTuneFrequencyHz,
  safeFiniteNumber,
  safeFixed,
  anrPreset,
  anfPreset,

  // Settings clamp/normalize
  clampSampleRateHz,
  clampRxAdc,
  clampRxAntenna,
  clampRxVolumeDb,
  normalizeNrMode,
  clampRxNoiseReductionLevel,
  normalizeNr2GainMethod,
  normalizeNr2NpeMethod,
  normalizeWbfmDeemphasis,
  clampTxPhaseRotatorCornerHz,
  clampPureSignalAttenuationDb,
  normalizeNbMode,
  clampRxNbThreshold,
  normalizeAgcMode,
  clampAgcGain,
  clampDspTapCount,
  clampDspDelay,
  clampDspGain,
  clampDspLeakage,
  clampTxDriveWatts,
  clampTxMicGainDb,
  normalizeTxMeterMode,
  clampTwoToneFreqHz,
  clampTwoToneLevelDb,
  clampTwoToneDelayMs,
  clampTxDexpThresholdDb,
  clampTxDexpExpansionDb,
  clampTxSpeechProcessorGainDb,
  clampEqGainDb,
  sanitizeEqBands,
  sanitizeCfcBands,
  clampDisplayDb,
  clampSpectrumAverage,
  clampWaterfallSpeed,
  clampWaterfallContrast,
  normalizeWaterfallPalette,
  normalizeSpectrumTraceColor,
  clampSpectrumVisualEffect,
  sanitizePhonePanels,
  normalizeBandMemory,

  PaCalibrationPanel, paCalibrationCommand, TxPowerDraft,

  // Audio
  RxTraceCapture,
  volumeAmplitudeFromDb,
  AdaptivePlaybackRateController,
  prepareAudioForPlayback,
  buildAudioScopeSnapshot,
  audioFramesToMilliseconds,
  formatRxLatencyDiagnostic,
  rxAudioArrivalJitterMs,
  summarizeRxAudioJitter,
  buildRxAudioStartCommand,
  rxAudioTransportProfile,
  buildTxAudioProfileCommands,
  voodoo38kTxAudioProfile,

  // DSP
  FftProcessor,
  acceptsTxDisplayFrame,
  txDisplayStatus,
  RfMonitorState,
  CorrectionMonitorState,
  mountCorrectionMonitor,
  mountPsHealthMonitor,
  resetPanelLayouts,
  mountRfMonitor,
  latestTxDisplayWindow,
  RxSpectrumAccumulator,
  compareRxSpectrumCaptures,
  rxSpectrumSettingsMatch,
  detectPeakInPassband,
  emptyPeakAssistTrackingState,
  trackPeakAssist,
  displaySpanHz,
  displayPercentForOffsetHz,
  frequencyScaleTicks,
  visibleBinsForDisplay,
  shiftBinsHorizontally,
  smoothSpectrumTrace,
  smoothWaterfallBins,
  bandEdgesInView,
  autoRangeFromBins,

  // State
  createAppState,
  radioPrefsFromState,
  displayPrefsFromState,
  buildPerfSnapshot,
  buildPerfSummary,
  applyRadioPrefsToState,
  applyDisplayPrefsToState,
  normalizeAppStateInPlace,
  preferredResponsiveLayout,
  normalizeRadioControlContext,
  radioControlContextForTarget,
  txActionAvailability,
  txControlPresentationState,
  txVisualState,
  TX_VISUAL_STATE_BADGE_TEXT,
  TX_VISUAL_STATE_ANNOUNCEMENT,
  normalizeOperationsDrawerTarget,
  restoreOperationsDrawerSelection,
  selectOperationsDrawerTarget,
  adjacentSetupPanelId,
  normalizeSetupPanelId,
  SETTINGS_REGISTRY,
  SETTINGS_SECTIONS,
  searchSettings,
  LAYOUT_TIERS,
  LAYOUT_SAFETY_PINNED_IDS,
  defaultLayout,
  loadLayout,
  saveLayout,
  pinItem,
  unpinItem,
  reorderToolbar,
  clampSpectrumWaterfallRatio,
  nextPhoneSpectrumMode,
  normalizePhoneSpectrumMode,
  phoneSpectrumRatio,
  spectrumWaterfallRatioFromPointer,

  // Meter math
  lerp, moveToward, smoothToward, svgArcPath, dbmToSmDeg, formatSignalStrength, linearLevelToDbfs, instrumentOperatingState,
  auxDeg, txPowerToAuxDeg, swrToAuxDeg,
  normalizeInstrumentMeterMode, instrumentMeterDegrees,
  SM_CX, SM_CY, SM_R, SM_START, SM_END, SM_S9_DEG,
  AX_CX, AX_CY, AX_R, AX_START, AX_END, AX_SPAN,
  MULTI_START, MULTI_END,
  SMETER_ATTACK_MS, SMETER_RELEASE_MS, SMETER_PEAK_HOLD_MS, SMETER_PEAK_DROP_PER_SEC,
  TX_POWER_ATTACK_PER_SEC, TX_POWER_RELEASE_PER_SEC, TX_POWER_PEAK_HOLD_MS, TX_POWER_PEAK_DROP_PER_SEC,
  SWR_ATTACK_PER_SEC, SWR_RELEASE_PER_SEC,
};

// The existing page serves one library script. Install the presentation assets
// synchronously when it runs, before the following inline app script starts.
function installUiFoundation(): void {
  if (typeof document === 'undefined') return;

  if (!document.getElementById('saturn-ui-foundation')) {
    const style = document.createElement('style');
    style.id = 'saturn-ui-foundation';
    style.textContent = `${tokenCss}\n${primitiveCss}\n${layoutCss}\n${panelsCss}\n${receiveCss}\n${settingsCss}`;
    document.head.append(style);
  }

  const mountSprite = () => {
    if (!document.body || document.getElementById('saturn-ui-icon-sprite')) return;
    document.body.insertAdjacentHTML('afterbegin', iconSprite);
    // Keep the complete third-party notices with the delivered single-file UI.
    const notices = document.createElement('template');
    notices.id = 'saturn-ui-asset-notices';
    notices.textContent = `IBM Plex fonts (SIL OFL 1.1):\n${plexLicense}\nLucide icons (ISC/MIT):\n${iconLicense}`;
    document.body.append(notices);
  };

  if (document.body) mountSprite();
  else document.addEventListener('DOMContentLoaded', mountSprite, { once: true });
}

installUiFoundation();

export const SaturnRemoteNext = api;

(globalThis as typeof globalThis & { SaturnRemoteNext?: typeof api }).SaturnRemoteNext = api;
