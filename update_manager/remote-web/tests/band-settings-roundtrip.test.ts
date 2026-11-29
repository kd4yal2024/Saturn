import { readFileSync, writeFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { describe, expect, it, vi } from 'vitest';
import { createAppState } from '../src/state/app-state';
import { radioPrefsFromState, displayPrefsFromState } from '../src/state/prefs-from-state';
import { applyRadioPrefsToState, applyDisplayPrefsToState } from '../src/state/apply-prefs';
import { normalizeBandMemory, normalizeRadioPrefs } from '../src/settings/normalize';
import { buildAllRadioPrefsCommands } from '../src/tci/commands';
import { ManagedPcmSession, managedSettingsMessage, type ManagedCaptureFactory } from '../src/transport/managed-pcm';
import { applyTciText } from '../src/tci/apply';
import type { TciRadioState } from '../src/tci/state';
import { bandKeyForFrequency, normalizeBandGroup, HAM_BAND_EDGES_HZ, SWL_BANDS } from '../src/radio/band';
import { PureSignalReports, pureSignalTestView } from '../src/puresignal/test-view';
import type { ManagedPcmStatus } from '../src/transport/managed-pcm';
import { clampPureSignalAttenuationDb } from '../src/settings/normalize';
import { TxPowerDraft } from '../src/settings/tx-power';

const template = readFileSync(new URL('../../templates/saturn-remote-next.html', import.meta.url), 'utf8');
function source(name: string) {
  const start = template.indexOf(`    function ${name}(`);
  if (start < 0) throw Error(`Missing ${name}`);
  const end = template.indexOf('\n    }', start);
  return template.slice(start, end + 6);
}
function fixture() {
  const state = createAppState();
  Object.assign(state, { vfoA: 7_200_000, dds: 7_200_000, bandMemory: {}, connected: true,
    bridgeReady: true, remoteClientRole: 'operator', rxHeadphonesSupported: true, txMonitorSupported: true });
  const storage = new Map<string, string>();
  const sent: string[] = [], logs: string[] = [], tasks: Array<() => void> = [];
  const names = ['bandKeyForFrequency', 'bandPanelGroupForKey', 'setBandPanelGroup', 'saveBandPanelPreferences', 'currentRadioPrefs', 'applyRadioPrefsObject', 'currentDisplayPrefs',
    'currentBandMemoryEntry', 'rememberCurrentBandSettings', 'noteBandDisplayEdit', 'applyBandMemoryForFrequency',
    'frequencyTuneCommand', 'recallBandFrequency', 'setFrequency', 'recallFrequencyEntryBand', 'recallOperationsBandMemory', 'saveRadioPrefs', 'scheduleRemoteSettingsSave', 'restoreLocalAudioPreferences',
    'sendCurrentRadioPrefsToBridge'];
  const context = {
    state, console, txPowerDraft: new TxPowerDraft(), receiveOnlyValidationSession: false, REMOTE_FIXED_RX_ADC: 0,
    BAND_MEMORY_KEY: 'bandMemory', BAND_PANEL_KEY: 'bandGroup', _bandKeyForFrequency: bandKeyForFrequency, RADIO_PREFS_KEY: 'radioPrefs', REMOTE_SETTINGS_SAVE_DEBOUNCE_MS: 750,
    remoteSettingsSaveTimer: null, satpSourceRequestAt: 0,
    localStorage: { setItem: (k: string, v: string) => storage.set(k, v) },
    window: { setTimeout: (f: () => void) => { tasks.push(f); return tasks.length; }, clearTimeout: vi.fn() },
    _next: { radioPrefsFromState, displayPrefsFromState, applyRadioPrefsToState,
      buildAllRadioPrefsCommands, managedSettingsMessage, normalizeBandGroup },
    activeVfoFrequency: () => state.activeVfo === 'B' ? state.vfoB : state.vfoA,
    applyDisplayPrefsObject: (prefs: Record<string, unknown>) => applyDisplayPrefsToState(prefs, state),
    logEvent: (s: string) => logs.push(s), $: () => null,
    currentRemoteSettings: () => ({ radioPrefs: radioPrefsFromState(state), bandMemory: state.bandMemory }),
    persistLocalSettingsFallback: vi.fn(), saveRemoteSettingsToServer: vi.fn(),
    shiftDisplayForCenterChange: vi.fn(), updateTuneVisuals: vi.fn(), updateUi: vi.fn(),
    selectReceiveMode: (mode: string) => { state.mode = mode; return true; },
    resumeRxMediaAfterBandChange: vi.fn(), closeFrequencyEntry: vi.fn(), recordOperatorFault: vi.fn(),
    sendTci: (s: string) => sent.push(s), managedPcmSelected: () => true,
    applyTxSourceOverrides: vi.fn(), generatedTxSourceActive: () => false,
    managedPcm: { status: () => ({ manualAttenuationSupported: true, autoAdaptationSupported: true }) },
  };
  const api = runInNewContext(`${names.map(source).join('\n')}\n({${names.join(',')}})`, context);
  return { state, storage, sent, logs, tasks, context, api };
}

function bandButtonRecall(f: ReturnType<typeof fixture>) {
  const marker = 'document.querySelectorAll("#band-grid .band-btn")';
  const handler = 'button.addEventListener("click", () => {';
  const band = template.lastIndexOf(marker);
  const start = template.indexOf(handler, band);
  const end = template.indexOf('\n        });', start);
  if (band < 0 || start < band || end <= start) throw Error('Missing band-button callback');
  return runInNewContext(`button => {${template.slice(start + handler.length, end)}\n}`, { ...f.context, ...f.api });
}

describe('automatic band operating settings', () => {
  it('does not replace saved 11m settings with the initial host defaults after reconnect', () => {
    const f=fixture(),recall=bandButtonRecall(f);
    Object.assign(f.state,{vfoA:27_385_000,vfoB:27_385_000,dds:27_385_000,txDrive:10,mode:'LSB',bandMemoryPristineConnection:true});
    f.state.bandMemory=normalizeBandMemory({'11m':{frequency:27_435_000,radioPrefs:{mode:'LSB',txDrive:60,txFilterLow:50,txFilterHigh:3850}},'40m':{frequency:7_262_000,radioPrefs:{mode:'USB',txDrive:50}}});
    recall({dataset:{band:'7150000',bandGroup:'ham'}});
    expect(normalizeBandMemory(f.state.bandMemory)['11m']?.frequency).toBe(27_435_000);
    expect(normalizeBandMemory(f.state.bandMemory)['11m']?.radioPrefs.txDrive).toBe(60);
    recall({dataset:{band:'27385000',bandGroup:'swl',bandMemoryGroup:'ham'}});
    expect(f.state.vfoA).toBe(27_435_000);expect(f.state.txDrive).toBe(60);expect(f.state.txFilterHigh).toBe(3850);
  });
  it('records a fresh VFO target immediately without replacing saved preferences with reconnect defaults',()=>{
    const f=fixture(),recall=bandButtonRecall(f);
    Object.assign(f.state,{vfoA:27_385_000,dds:27_385_000,txDrive:10,bandMemoryPristineConnection:true});
    f.state.bandMemory=normalizeBandMemory({'11m':{frequency:27_435_000,radioPrefs:{mode:'LSB',txDrive:60}}});
    f.api.setFrequency(27_405_000);
    expect(normalizeBandMemory(f.state.bandMemory)['11m']?.frequency).toBe(27_405_000);
    expect(normalizeBandMemory(f.state.bandMemory)['11m']?.radioPrefs.txDrive).toBe(60);
    expect(JSON.parse(JSON.stringify(f.context.currentRemoteSettings())).bandMemory['11m'].frequency).toBe(27_405_000);
    recall({dataset:{band:'7150000',bandGroup:'ham'}});recall({dataset:{band:'27385000',bandGroup:'swl',bandMemoryGroup:'ham'}});
    expect(f.state.vfoA).toBe(27_405_000);expect(f.state.txDrive).toBe(60);
  });
  it('uses the current memory when an Operations button still holds an older entry',()=>{
    const f=fixture();
    Object.assign(f.state,{vfoA:27_385_000,dds:27_385_000,txDrive:10,bandMemoryPristineConnection:true});
    f.state.bandMemory=normalizeBandMemory({'11m':{frequency:27_435_000,radioPrefs:{mode:'LSB',txDrive:60}}});
    const oldEntry=f.state.bandMemory['11m'];
    f.api.setFrequency(27_405_000);f.api.recallOperationsBandMemory('11m',oldEntry);
    expect(f.state.vfoA).toBe(27_405_000);expect(f.state.txDrive).toBe(60);expect(f.state.bandPanelGroup).toBe('swl');
  });
  it('keeps intentional radio and display edits made before the first recall',()=>{
    for(const edit of ['radio','display']){
      const f=fixture(),recall=bandButtonRecall(f);
      f.state.bandMemory=normalizeBandMemory({'40m':{frequency:7_210_000,radioPrefs:{txDrive:60},displayZoom:3}});
      Object.assign(f.state,{bandMemoryPristineConnection:true,txDrive:30,displayZoom:8});
      if(edit==='radio')f.api.saveRadioPrefs();
      else f.api.noteBandDisplayEdit({target:{closest:()=>({id:'display-zoom'})}});
      recall({dataset:{band:'14200000',bandGroup:'ham'}});recall({dataset:{band:'7150000',bandGroup:'ham'}});
      expect(f.state.txDrive).toBe(30);expect(f.state.displayZoom).toBe(8);
    }
  });
  it('does not save the previous band settings under a new frequency while connected owner cleanup is pending', () => {
    const f = fixture();
    Object.assign(f.state, { vfoA: 27_385_000, vfoB: 27_385_000, dds: 27_385_000,
      mode: 'LSB', txDrive: 60, rxAttenuationDb: 0, rxHeadphonesSupported: false, txMonitorSupported: false });
    f.state.bandMemory = normalizeBandMemory({ '40m': { frequency: 7_262_000,
      radioPrefs: { mode: 'USB', txDrive: 50, rxAttenuationDb: 10 } } });
    const begin = template.indexOf('      changed: status => {');
    const end = template.indexOf('\n      },\n    });', begin);
    if (begin < 0 || end <= begin) throw Error('Missing production managed status callback');
    const changed = runInNewContext(`status => {${template.slice(begin + '      changed: status => {'.length, end)}\n}`, {
      ...f.context, scheduleUiRefresh: vi.fn(), setPtt: vi.fn(),
    });
    let now = 0;
    const wire: string[] = [];
    const session = new ManagedPcmSession({ now: () => now, capture: vi.fn<ManagedCaptureFactory>(), changed });
    session.select(true);
    const epoch = session.connect(s => { if (managedSettingsMessage(s)) wire.push(s); }, () => { throw Error('No TX media in band recall'); });
    session.setOperator(true);
    let serial = 1, config = 1;
    const receive = (text: string) => {
      session.text(text, epoch);
      const parsed = applyTciText(session.filterTuningEcho(text), f.state as unknown as TciRadioState);
      Object.assign(f.state, parsed.state);
      session.setOperator(true);
    };
    receive('saturn_tx_media_caps:psg1,pcm,owner1,transactions1;tx_codec_accept:0,pcm;ready;saturn_tx_owner:shared,1,ReadyOff,1,1,tci,true,none;saturn_tx_committed_drive:0,1,60;');
    f.context.managedPcm = session as typeof f.context.managedPcm;
    Object.assign(f.context, { sendTci: (text: string, options?: { navigation?: boolean }) => session.sendControl(text, options) });
    let host = { ...f.state };
    const completeNext = () => {
      const text = wire.shift();
      if (!text) throw Error('No pending control transaction');
      const id = ++config;
      receive(`tx_config:0,${id},queued,${config};`);
      host = applyTciText(text, host as unknown as TciRadioState).state as unknown as typeof host;
      receive(`saturn_tx_owner:shared,${++serial},ReadyOff,${serial},${config},tci,true,none;`
        + `saturn_tx_committed_drive:0,${config},${host.txDrive};`
        + `vfo:0,0,${host.vfoA};vfo:0,1,${host.vfoB};dds:0,${host.dds};`
        + `modulation:0,${host.mode};tx_drive:0,${host.txDrive};rx_attenuation:0,${host.rxAttenuationDb};`
        + `tx_config:0,${id},applied,${config};`);
    };
    bandButtonRecall(f)({ dataset: { band: '7150000', bandGroup: 'ham' } });
    completeNext(); // First real owner commit: callbacks, parsed echoes, receipt.
    now = 800;
    session.tick();
    f.tasks.at(-1)!(); // The production 750-ms autosave runs before a later commit.
    const saved = normalizeBandMemory(f.state.bandMemory);
    expect(saved['40m']?.radioPrefs.mode).toBe('USB');
    expect(saved['40m']?.radioPrefs.txDrive).toBe(50);
    expect(saved['11m']?.radioPrefs.txDrive).toBe(60);
    expect(session.status().phase).not.toBe('fault');
  });

  it('retains 27 MHz 11m settings through 40m and reload without colliding with SWL 11m', () => {
    const f = fixture(), recall = bandButtonRecall(f);
    recall({ dataset: { band: '25900000', bandGroup: 'swl', mode: 'AM' } });
    f.api.setFrequency(27_385_000);
    expect(f.state.bandMemoryGroup).toBe('ham');
    Object.assign(f.state, { mode: 'LSB', rxAttenuationDb: 14, txDrive: 40, txMicGainDb: 3,
      filterLow: 100, filterHigh: 3800, displayZoom: 5, pureSignalEnabled: true,
      preferredPureSignalMode: 'auto', pureSignalAutoAttenuate: true });
    // Save on leaving, without requiring an intervening settings edit/autosave.
    recall({ dataset: { band: '7150000', bandGroup: 'ham' } });
    f.api.setFrequency(7_218_500);
    Object.assign(f.state, { mode: 'USB', rxAttenuationDb: 6, txDrive: 10, displayZoom: 2 });
    recall({ dataset: { band: '25900000', bandGroup: 'swl', mode: 'AM' } });
    f.api.setFrequency(25_950_000);
    Object.assign(f.state, { mode: 'SAM', rxAttenuationDb: 20 });
    recall({ dataset: { band: '27385000', bandGroup: 'ham' } });
    expect(f.state.vfoA).toBe(27_385_000);
    expect(f.state.mode).toBe('LSB');
    expect(f.state.rxAttenuationDb).toBe(14);
    expect(f.state.txDrive).toBe(40);
    expect(f.state.txMicGainDb).toBe(3);
    expect(f.state.filterLow).toBe(100);
    expect(f.state.filterHigh).toBe(3800);
    expect(f.state.displayZoom).toBe(5);
    expect(f.state.preferredPureSignalMode).toBe('auto');
    f.api.setFrequency(27_435_000);
    f.api.recallFrequencyEntryBand({ dataset: { freqBand: '7150000' } });
    expect(f.state.vfoA).toBe(7_218_500);
    expect(f.state.rxAttenuationDb).toBe(6);
    f.api.recallFrequencyEntryBand({ dataset: { freqBand: '27385000' } });
    expect(f.state.vfoA).toBe(27_435_000);
    expect(f.state.txDrive).toBe(40);
    const saved = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    expect(saved['11m']?.frequency).toBe(27_435_000);
    expect(saved['SWL 11m']?.frequency).toBe(25_950_000);
    const next = fixture();
    next.state.bandMemory = saved;
    bandButtonRecall(next)({ dataset: { band: '27385000', bandGroup: 'ham' } });
    expect(next.state.vfoA).toBe(27_435_000);
    expect(next.state.rxAttenuationDb).toBe(14);
    expect(next.state.txDrive).toBe(40);
    bandButtonRecall(next)({ dataset: { band: '25900000', bandGroup: 'swl', mode: 'AM' } });
    expect(next.state.vfoA).toBe(25_950_000);
    expect(next.state.mode).toBe('SAM');
    expect(next.sent.join('')).not.toContain('trx:0,true');
  });

  it('keeps the latest frequency and settings when the current band is clicked again, including keypad recall', () => {
    for (const [group, button, first, latest, mode] of [
      ['ham', '7150000', 7_210_000, 7_224_500, 'LSB'],
      ['swl', '7350000', 7_325_000, 7_345_000, 'SAM'],
    ] as const) {
      const f = fixture(), recall = bandButtonRecall(f);
      Object.assign(f.state, { vfoA: first, dds: first, bandMemoryGroup: group });
      f.api.rememberCurrentBandSettings();
      f.api.setFrequency(latest);
      Object.assign(f.state, { mode, rxAttenuationDb: 17, displayZoom: 5 });
      recall({ dataset: { band: button, bandGroup: group, mode: group === 'swl' ? 'AM' : undefined } });
      expect(f.state.vfoA).toBe(latest);
      expect(f.state.mode).toBe(mode);
      expect(f.state.rxAttenuationDb).toBe(17);
      expect(f.state.displayZoom).toBe(5);
      if (group === 'ham') {
        f.api.setFrequency(latest + 100);
        f.api.recallFrequencyEntryBand({ dataset: { freqBand: button, freqMode: 'LSB' } });
        expect(f.state.vfoA).toBe(latest + 100);
      }
    }
  });

  it('saves and restores the last tuned frequency and operating settings for every Ham and SWL band after reload', () => {
    const f = fixture(), recall = bandButtonRecall(f);
    const bands = [
      ...HAM_BAND_EDGES_HZ.map(b => ({ ...b, group: 'ham', mode: 'LSB' })),
      ...SWL_BANDS.map(b => ({ ...b, group: 'swl', mode: 'SAM' })),
    ];
    const expected = bands.map((b, i) => ({ ...b, frequency: b.start + 500 + i * 100,
      attenuation: i % 32, zoom: 1 + i % 8, key: b.group === 'swl' ? `SWL ${b.label}` : b.label }));
    for (const b of expected) {
      recall({ dataset: { band: `${b.start}`, bandGroup: b.group, mode: b.group === 'swl' ? 'AM' : undefined } });
      f.api.setFrequency(b.frequency);
      Object.assign(f.state, { mode: b.mode, rxAttenuationDb: b.attenuation, displayZoom: b.zoom });
    }
    // Leaving the final band must persist it too, even before the debounce runs.
    recall({ dataset: { band: '7150000', bandGroup: 'ham' } });
    const saved = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    const next = fixture(), nextRecall = bandButtonRecall(next);
    next.state.bandMemory = saved;
    Object.assign(next.state, { vfoA: 6_500_000, dds: 6_500_000 });
    for (const b of expected) {
      expect(saved[b.key]?.frequency).toBe(b.frequency);
      nextRecall({ dataset: { band: `${b.start}`, bandGroup: b.group, mode: b.group === 'swl' ? 'AM' : undefined } });
      expect(next.state.vfoA).toBe(b.frequency);
      expect(next.state.vfoB).toBe(b.frequency);
      expect(next.state.mode).toBe(b.mode);
      expect(next.state.rxAttenuationDb).toBe(b.attenuation);
      expect(next.state.displayZoom).toBe(b.zoom);
    }
  });

  it('saves the active VFO B frequency when leaving HF and SWL bands', () => {
    const f = fixture(), recall = bandButtonRecall(f);
    Object.assign(f.state, { activeVfo: 'B', vfoA: 14_200_000, vfoB: 7_238_500, dds: 7_238_500 });
    recall({ dataset: { band: '6000000', bandGroup: 'swl', mode: 'AM' } });
    f.api.setFrequency(6_080_000);
    recall({ dataset: { band: '7150000', bandGroup: 'ham' } });
    expect(f.state.vfoB).toBe(7_238_500);
    recall({ dataset: { band: '6000000', bandGroup: 'swl', mode: 'AM' } });
    expect(f.state.vfoB).toBe(6_080_000);
    expect(normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!))['40m']?.frequency).toBe(7_238_500);
  });

  it('recalls Operations memories using their HF/SWL identity at overlapping frequencies', () => {
    const f = fixture();
    f.state.bandMemory = normalizeBandMemory({
      '80m': { frequency: 3_955_000, radioPrefs: { mode: 'LSB', rxAttenuationDb: 10 } },
      'SWL 75m': { frequency: 3_975_000, radioPrefs: { mode: 'SAM', rxAttenuationDb: 20 } },
    });
    for (const key of ['SWL 75m', '80m', 'SWL 75m']) {
      f.api.recallOperationsBandMemory(key, f.state.bandMemory[key]);
      const swl = key.startsWith('SWL ');
      expect(f.state.vfoA).toBe(swl ? 3_975_000 : 3_955_000);
      expect(f.state.mode).toBe(swl ? 'SAM' : 'LSB');
      expect(f.state.rxAttenuationDb).toBe(swl ? 20 : 10);
      expect(f.state.bandMemoryGroup).toBe(swl ? 'swl' : 'ham');
      expect(JSON.parse(f.storage.get('bandGroup')!).memory).toBe(swl ? 'swl' : 'ham');
    }
    const saved = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    expect(saved['80m']?.frequency).toBe(3_955_000);
    expect(saved['SWL 75m']?.frequency).toBe(3_975_000);
  });

  it('recalls distinct Ham and SWL memories through the real band-button callback, including overlapping frequencies', () => {
    const f = fixture();
    const band = template.lastIndexOf('document.querySelectorAll("#band-grid .band-btn")');
    const start = template.indexOf('button.addEventListener("click", () => {', band)
      + 'button.addEventListener("click", () => {'.length;
    const end = template.indexOf('\n        });', start);
    const recall = runInNewContext(`button => {${template.slice(start, end)}\n}`, { ...f.context, ...f.api });
    f.api.setFrequency(3_950_000);
    Object.assign(f.state, { mode: 'LSB', rxAttenuationDb: 10 }); f.api.saveRadioPrefs();
    recall({ dataset: { band: '3950000', bandGroup: 'swl', mode: 'AM' } });
    expect(f.state.mode).toBe('AM');
    expect(f.state.bandMemoryGroup).toBe('swl');
    f.api.setFrequency(3_975_000);
    Object.assign(f.state, { mode: 'SAM', rxAttenuationDb: 20 }); f.api.saveRadioPrefs();
    recall({ dataset: { band: '3800000', bandGroup: 'ham' } });
    expect(f.state.vfoA).toBe(3_950_000); expect(f.state.mode).toBe('LSB');
    expect(f.state.rxAttenuationDb).toBe(10);
    recall({ dataset: { band: '3950000', bandGroup: 'swl', mode: 'AM' } });
    expect(f.state.vfoA).toBe(3_975_000); expect(f.state.mode).toBe('SAM');
    expect(f.state.rxAttenuationDb).toBe(20);
    const stored = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    expect(stored['80m']!.frequency).toBe(3_950_000);
    expect(stored['SWL 75m']!.frequency).toBe(3_975_000);
    expect(stored['SWL 75m']!.radioPrefs.mode).toBe('SAM');
    expect(JSON.parse(f.storage.get('bandGroup')!).memory).toBe('swl');
  });

  it('does not carry an uncommitted power drag into another band or loaded profile',()=>{
    const f=fixture();f.context.txPowerDraft.preview(100);
    f.api.applyRadioPrefsObject({txDrive:20});
    expect(f.context.txPowerDraft.displayed(f.state.txDrive)).toBe(20);
    f.context.txPowerDraft.preview(50);
    f.api.setFrequency(14_200_000);
    expect(f.context.txPowerDraft.editing).toBe(false);
  });
  it('renders actual Auto ATT state, restores the manual preset and preserves an active slider edit',()=>{
    const f=fixture();f.state.pureSignalAttenuationDb=18;
    const m:ManagedPcmStatus={selected:true,phase:'ready',reason:'ready',pendingSettings:0,lastTransaction:'applied',
      source:'tci',sentFrames:0,ownerPhase:'ReadyOff',microphonePreparation:'ready',psCapability:'single',manualAttenuationSupported:true};
    const slider={value:'18',disabled:false},checkbox={checked:true,disabled:false},readout={textContent:''},label={textContent:''},status={textContent:''};
    const nodes:Record<string,unknown>={'setup-tx-puresignal-attenuation':slider,'setup-tx-puresignal-auto-attenuate':checkbox,
      'setup-tx-puresignal-attenuation-readout':readout,'setup-tx-puresignal-auto-attenuate-label':label,
      'setup-ps-auto-att-status':status,'setup-ps-attended':{closest:()=>({hidden:false})}};
    const doc:{activeElement:unknown}={activeElement:null};
    const sync=runInNewContext(`${source('syncPureSignalPanel')}\nsyncPureSignalPanel`,{state:f.state,document:doc,$:(id:string)=>nodes[id]??null,
      pureSignalPanelView:()=>pureSignalTestView(f.state,m,new PureSignalReports(),0),managedPcm:{status:()=>m},managedPcmSelected:()=>true,
      renderPsHealthMonitor:vi.fn(),performance:{now:()=>0},clampPureSignalAttenuationDb});
    sync();expect(checkbox.checked).toBe(false);expect(checkbox.disabled).toBe(true);expect(label.textContent).toContain('unavailable');
    m.autoAttenuationSupported=true;m.autoAttenuationEnabled=true;
    m.autoAttStatus={phase:'stable',db:12,appliedDb:12,info:152,frequencyHz:7_200_000,keyed:true};
    sync();expect(checkbox.checked).toBe(true);expect(checkbox.disabled).toBe(false);
    m.autoAttStatus={phase:'limited',db:0,appliedDb:0,info:91,frequencyHz:3_897_000,keyed:true};sync();expect(status.textContent).toContain('at minimum attenuation');
    m.autoAttStatus={phase:'limited',db:31,appliedDb:31,info:258,frequencyHz:7_200_000,keyed:true};sync();expect(status.textContent).toContain('at maximum attenuation');
    m.autoAttStatus={phase:'stable',db:12,appliedDb:12,info:152,frequencyHz:7_200_000,keyed:true};
    f.state.txPhase='keyed';m.phase='streaming';m.ownerPhase='Active';sync();expect(checkbox.disabled).toBe(true);
    expect(slider.value).toBe('12');expect(slider.disabled).toBe(true);expect(f.state.pureSignalAttenuationDb).toBe(18);
    f.state.txPhase='rx';m.phase='ready';m.ownerPhase='ReadyOff';m.autoAttenuationEnabled=false;sync();expect(slider.value).toBe('18');expect(slider.disabled).toBe(false);
    m.autoAttenuationEnabled=true;m.psMode='off';sync();expect(slider.value).toBe('18');expect(slider.disabled).toBe(false);
    expect(status.textContent).toContain('PS-off uses the manual');
    doc.activeElement=slider;slider.value='23';readout.textContent='23 dB requested';sync();
    expect(slider.value).toBe('23');expect(readout.textContent).toBe('23 dB requested');
  });
  it('saves the actual Auto ATT checkbox per band and sends it only to a capable shared host',()=>{
    const f=fixture();
    f.context.managedPcm.status=()=>({manualAttenuationSupported:true,autoAdaptationSupported:true,autoAttenuationSupported:true});
    const marker='$("setup-tx-puresignal-auto-attenuate").addEventListener("change", () => {';
    const start=template.indexOf(marker)+marker.length,end=template.indexOf('\n      });',start);
    let checked=true,allowed=true;
    const change=runInNewContext(`() => {${template.slice(start,end)}\n}`,{...f.context,...f.api,$:()=>({checked}),pureSignalPanelView:()=>({canSetAutoAttenuation:allowed}),syncSetupMenuFields:vi.fn()});
    f.state.pureSignalAttenuationDb=18;change();
    expect(f.sent.at(-1)).toBe('tx_puresignal_auto_attenuate:0,true;');
    f.api.setFrequency(14_200_000);checked=false;f.state.pureSignalAttenuationDb=7;change();
    f.sent.length=0;f.api.setFrequency(7_200_000);
    expect(f.state.pureSignalAutoAttenuate).toBe(true);expect(f.state.pureSignalAttenuationDb).toBe(18);
    expect(f.sent.join('')).toContain('tx_puresignal_auto_attenuate:0,true;');
    f.api.setFrequency(14_200_000);expect(f.state.pureSignalAutoAttenuate).toBe(false);expect(f.state.pureSignalAttenuationDb).toBe(7);
    const saved=f.storage.get('bandMemory');allowed=false;checked=true;change();
    expect(f.storage.get('bandMemory')).toBe(saved);expect(f.state.pureSignalAutoAttenuate).toBe(false);
  });
  it('saves changes immediately and restores distinct 40m / 20m setups through actual tuning functions', () => {
    const f = fixture();
    Object.assign(f.state, { mode: 'LSB', txDrive: 60, txMicGainDb: 0, rxAntenna: 2,
      rxAttenuationDb: 10, rxFilterShiftHz: -150, rxSsqlEnabled: true, rxSsqlThreshold: 37,
      preferredRxHeadphones: true, preferredTxMonitor: true, txMonitorLevelDb: -18,
      cfcEnabled: true, cfcPrecomp: 4, cfcBands: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
      txEqBands: [0, 1, -2, 3, -4, 5, -6, 7, -8, 9, -10], waterfallPalette: 'ember', displayZoom: 4,
      pureSignalEnabled: true, preferredPureSignalMode: 'auto', twoToneEnabled: true,
      txOpusOverrideEnabled: true });
    f.api.saveRadioPrefs();
    const saved = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    expect(saved['40m']?.radioPrefs.twoToneEnabled).toBe(false);
    expect(saved['40m']?.radioPrefs.cfcEnabled).toBe(true);
    expect(saved['40m']?.radioPrefs.txEqBands).toEqual(f.state.txEqBands);
    f.api.setFrequency(14_200_000);
    Object.assign(f.state, { mode: 'USB', txDrive: 25, txMicGainDb: 6, rxAntenna: 1,
      rxAttenuationDb: 0, rxFilterShiftHz: 300, rxSsqlEnabled: false, preferredRxHeadphones: false,
      preferredTxMonitor: false, cfcEnabled: false, cfcPrecomp: 0, waterfallPalette: 'ice', displayZoom: 8 });
    f.api.saveRadioPrefs();
    f.api.setFrequency(7_210_000);
    expect(f.state.mode).toBe('LSB'); expect(f.state.txDrive).toBe(60);
    expect(f.state.txMicGainDb).toBe(0); expect(f.state.rxAntenna).toBe(2);
    expect(f.state.rxAttenuationDb).toBe(10); expect(f.state.rxFilterShiftHz).toBe(-150);
    expect(f.state.rxSsqlEnabled).toBe(true); expect(f.state.rxSsqlThreshold).toBe(37);
    expect(f.state.preferredRxHeadphones).toBe(false); expect(f.state.preferredTxMonitor).toBe(false);
    expect(f.state.txMonitorLevelDb).toBe(-18); expect(f.state.cfcEnabled).toBe(true);
    expect(f.state.preferredPureSignalMode).toBe('auto');
    expect(f.state.waterfallPalette).toBe('ember'); expect(f.state.displayZoom).toBe(4);
    expect(f.state.vfoA).toBe(7_210_000); // tuning destination, not old saved frequency
    const commands = f.sent.join('');
    expect(commands).toContain('tx_drive:0,60;'); expect(commands).toContain('tx_mic_gain:0,0.0;');
    expect(commands).toContain('rx_attenuation:0,10;'); expect(commands).toContain('rx_headphones:0,false;');
    expect(commands).toContain('tx_monitor:0,false;'); expect(commands).toContain('tx_puresignal_mode:0,auto;');
    expect(commands).not.toContain('tx_two_tone:0,true;'); expect(commands).not.toContain('trx:0,true');
    f.api.setFrequency(14_250_000);
    expect(f.state.mode).toBe('USB'); expect(f.state.txDrive).toBe(25);
    expect(f.state.rxFilterShiftHz).toBe(300); expect(f.state.preferredRxHeadphones).toBe(false);
    expect(f.state.waterfallPalette).toBe('ice'); expect(f.state.displayZoom).toBe(8);
  });

  it('does not overwrite the destination memory before band-button or keypad recall applies it', () => {
    const f = fixture();
    f.state.bandMemory = normalizeBandMemory({ '20m': { frequency: 14_225_000,
      radioPrefs: { mode: 'USB', txDrive: 75, txMicGainDb: -3, rxAttenuationDb: 20,
        cfcEnabled: true, cfcPrecomp: 7, cfcBands: Array(11).fill(6) }, displayZoom: 6 } });
    const band = template.lastIndexOf('document.querySelectorAll("#band-grid .band-btn")');
    const callbackStart = template.indexOf('button.addEventListener("click", () => {', band)
      + 'button.addEventListener("click", () => {'.length;
    const callbackEnd = template.indexOf('\n        });', callbackStart);
    const recall = runInNewContext(`button => {${template.slice(callbackStart, callbackEnd)}\n}`, {
      ...f.context, ...f.api,
    });
    recall({ dataset: { band: '14200000', mode: 'USB' } });
    expect(f.state.vfoA).toBe(14_225_000); expect(f.state.txDrive).toBe(75);
    expect(f.state.rxAttenuationDb).toBe(20); expect(f.state.cfcPrecomp).toBe(7);
    expect(f.state.displayZoom).toBe(6);
    f.api.recallFrequencyEntryBand({ dataset: { freqBand: '7200000', freqMode: 'LSB' } });
    expect(f.state.txDrive).toBe(10); expect(f.state.vfoA).toBe(7_200_000);
    f.api.recallFrequencyEntryBand({ dataset: { freqBand: '14200000', freqMode: 'USB' } });
    expect(f.state.txDrive).toBe(75); expect(f.state.txMicGainDb).toBe(-3);
  });

  it('round-trips a persisted band into a fresh page without treating saved audio choices as host acknowledgement', () => {
    const f = fixture();
    Object.assign(f.state, { preferredRxHeadphones: true, preferredTxMonitor: true, txMonitorLevelDb: -12,
      rxAttenuationDb: 17, rxFilterShiftHz: 240, preferredPureSignalMode: 'auto', pureSignalEnabled: true });
    f.api.saveRadioPrefs();
    const next = fixture();
    // Device choices are loaded from global preferences, not a band entry.
    next.api.applyRadioPrefsObject(JSON.parse(f.storage.get('radioPrefs')!));
    next.state.bandMemory = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    next.api.applyBandMemoryForFrequency(7_200_000);
    expect(next.state.rxHeadphonesEnabled).toBe(false); expect(next.state.txMonitorEnabled).toBe(false);
    expect(next.state.preferredRxHeadphones).toBe(true);
    next.state.txMonitorLevelDb = -30; // initial host snapshot must not erase saved level
    next.api.restoreLocalAudioPreferences();
    expect(next.sent).toEqual(['rx_headphones:0,true;', 'tx_monitor_level:0,-12;', 'tx_monitor:0,true;']);
    expect(next.api.currentRadioPrefs().pureSignalMode).toBe('auto');
    next.state.rxHeadphonesSupported = false; next.state.txMonitorSupported = false;
    next.sent.length = 0; next.api.restoreLocalAudioPreferences(); expect(next.sent).toEqual([]);
    expect(next.api.currentRadioPrefs().rxHeadphonesEnabled).toBe(true);
  });

  it('does not replay absent or stale client PA calibration over the host profile',()=>{
    const f=fixture();f.state.txPaCalibrationSupported=true;
    for(const profile of [null,Array(12).fill(42)]) {
      f.state.txPaCalibration=profile;f.sent.length=0;
      f.api.sendCurrentRadioPrefsToBridge();
      f.api.sendCurrentRadioPrefsToBridge(f.api.currentRadioPrefs(),{restoreTx:true});
      expect(f.sent.join('')).not.toContain('tx_pa_calibration:');
    }
  });
  it('keeps local outputs global across old band memories and never re-arms MON on reconnect',()=>{
    const f=fixture();Object.assign(f.state,{preferredRxHeadphones:true,preferredTxMonitor:false,txMonitorLevelDb:-24});
    f.state.bandMemory=normalizeBandMemory({'20m':{frequency:14200000,radioPrefs:{rxHeadphonesEnabled:false,txMonitorEnabled:true,txMonitorLevelDb:-6}}});
    f.api.setFrequency(14200000);
    expect(f.state.preferredRxHeadphones).toBe(true);expect(f.state.preferredTxMonitor).toBe(false);expect(f.state.txMonitorLevelDb).toBe(-24);
    f.state.preferredTxMonitor=true;f.sent.length=0;f.api.sendCurrentRadioPrefsToBridge();
    expect(f.sent).toContain('tx_monitor:0,false;');expect(f.state.preferredTxMonitor).toBe(false);
  });
  it('manual tuning out of SWL resolves overlapping amateur ranges without stealing explicit SWL recall',()=>{
    const f=fixture();Object.assign(f.state,{vfoA:6000000,dds:6000000,bandMemoryGroup:'swl'});
    f.state.bandMemory=normalizeBandMemory({'40m':{frequency:7200000,radioPrefs:{mode:'LSB'}},'SWL 41m':{frequency:7350000,radioPrefs:{mode:'AM'}}});
    f.api.setFrequency(7250000);expect(f.state.bandMemoryGroup).toBe('ham');expect(f.state.mode).toBe('LSB');
    Object.assign(f.state,{vfoA:7350000,dds:7350000,bandMemoryGroup:'swl',mode:'AM'});
    f.api.setFrequency(7340000);expect(f.state.bandMemoryGroup).toBe('swl');expect(f.state.mode).toBe('AM');
    f.api.setFrequency(7250000,false,{absolute:true});expect(f.state.bandMemoryGroup).toBe('ham');expect(f.state.mode).toBe('LSB');
  });
  it('keeps viewer/receive-validation sessions from rewriting band memories', () => {
    const f = fixture(); f.state.remoteClientRole = 'viewer'; f.api.saveRadioPrefs();
    expect(f.storage.has('bandMemory')).toBe(false);
    const valid = fixture(); valid.context.receiveOnlyValidationSession = true;
    valid.api.rememberCurrentBandSettings(); expect(valid.storage.has('bandMemory')).toBe(false);
  });

  it('restores managed TX prefs only for an explicit recall; reconnect keeps the host TX configuration', () => {
    const f = fixture(); f.api.sendCurrentRadioPrefsToBridge();
    expect(f.sent.join('')).not.toContain('tx_drive:');
    f.sent.length = 0; f.api.sendCurrentRadioPrefsToBridge(undefined, { restoreTx: true });
    expect(f.sent.join('')).toContain('tx_drive:0,10;');
  });

  it('preserves a zero-dB gate threshold and distinct PS Auto/Off settings', () => {
    const f = fixture();
    Object.assign(f.state, { txNoiseGateThresholdDb: 0, preferredPureSignalMode: 'auto', pureSignalEnabled: true });
    f.api.saveRadioPrefs();
    const memory = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    expect(memory['40m']?.radioPrefs.txNoiseGateThresholdDb).toBe(0);
    f.state.bandMemory = memory; f.api.applyBandMemoryForFrequency(7_200_000);
    expect(f.state.txNoiseGateThresholdDb).toBe(0); expect(f.state.preferredPureSignalMode).toBe('auto');
    expect(normalizeRadioPrefs({ pureSignalMode: 'off', pureSignalEnabled: true }).pureSignalEnabled).toBe(false);
    expect(normalizeRadioPrefs({ pureSignalMode: 'auto', pureSignalEnabled: false }).pureSignalEnabled).toBe(true);
  });

  it('persists distinct PS mode, Auto ATT preference and manual attenuation per band across a fresh page', () => {
    const f = fixture();
    Object.assign(f.state, { pureSignalEnabled: true, preferredPureSignalMode: 'auto',
      pureSignalAutoAttenuate: true, pureSignalAttenuationDb: 17 });
    f.api.saveRadioPrefs();
    f.api.setFrequency(14_200_000);
    Object.assign(f.state, { pureSignalEnabled: false, preferredPureSignalMode: 'off',
      pureSignalAutoAttenuate: false, pureSignalAttenuationDb: 0 });
    f.api.saveRadioPrefs();

    const next = fixture();
    next.state.bandMemory = normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!));
    Object.assign(next.state, { vfoA: 3_899_000, dds: 3_899_000 });
    for (const [frequency, mode, autoAtt, attenuation] of [
      [7_200_000, 'auto', true, 17], [14_200_000, 'off', false, 0],
      [7_210_000, 'auto', true, 17],
    ] as const) {
      next.api.setFrequency(frequency);
      expect(next.state.preferredPureSignalMode).toBe(mode);
      expect(next.state.pureSignalEnabled).toBe(mode !== 'off');
      expect(next.state.pureSignalAutoAttenuate).toBe(autoAtt);
      expect(next.state.pureSignalAttenuationDb).toBe(attenuation);
      expect(next.sent.join('')).toContain(`tx_puresignal_attenuation:0,${attenuation};`);
    }
    // A saved preference is not a fabricated shared-host Auto ATT capability,
    // and recalling settings must not start two-tone or key the radio.
    expect(next.sent.join('')).not.toContain('tx_puresignal_auto_attenuate:');
    expect(next.sent.join('')).not.toMatch(/(?:trx|tx_two_tone):0,true/);
  });

  it('saves the actual PS attenuation slider choice before any host echo or band change', () => {
    const f = fixture();
    const marker = '$("setup-tx-puresignal-attenuation").addEventListener("change", () => {';
    const start = template.indexOf(marker) + marker.length;
    const end = template.indexOf('\n      });', start);
    let value = '23', allowed = true;
    const sync = vi.fn();
    const change = runInNewContext(`() => {${template.slice(start, end)}\n}`, {
      ...f.context, ...f.api, $: () => ({ value }),
      pureSignalPanelView: () => ({ canSetFeedbackAttenuation: allowed }),
      syncSetupMenuFields: sync,
    });
    change();
    expect(f.sent).toEqual(['tx_puresignal_attenuation:0,23;']);
    expect(normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!))['40m']?.radioPrefs.pureSignalAttenuationDb).toBe(23);
    expect(f.state.pureSignalAttenuationDb).toBe(23);
    f.api.setFrequency(14_200_000);
    value = '0'; change();
    f.api.setFrequency(7_200_000);
    expect(f.state.pureSignalAttenuationDb).toBe(23);
    f.api.setFrequency(14_200_000);
    expect(f.state.pureSignalAttenuationDb).toBe(0);

    const saved = f.storage.get('bandMemory');
    for (const invalid of ['32', '-1', '1.5', 'NaN']) {
      value = invalid; change();
    }
    allowed = false; value = '31'; change();
    expect(f.storage.get('bandMemory')).toBe(saved);
    expect(f.state.pureSignalAttenuationDb).toBe(0);
    expect(sync).toHaveBeenCalledTimes(5);
  });

  it('the legacy PS enable checkbox updates the same saved band mode as the PS tab', () => {
    const f = fixture();
    f.state.preferredPureSignalMode = 'auto'; f.state.pureSignalEnabled = true;
    const start = template.indexOf('$("setup-tx-puresignal-enabled").addEventListener("change", () => {')
      + '$("setup-tx-puresignal-enabled").addEventListener("change", () => {'.length;
    const end = template.indexOf('\n      });', start);
    let checked = false;
    const change = runInNewContext(`() => {${template.slice(start, end)}\n}`, {
      ...f.context, ...f.api, $: () => ({ checked }), pureSignalPanelView: () => ({ canCalibrate: true }),
      syncSetupMenuFields: vi.fn(), managedPcm: { preparePureSignal: vi.fn() },
    });
    change(); expect(f.api.currentRadioPrefs().pureSignalMode).toBe('off');
    checked = true; change(); expect(f.api.currentRadioPrefs().pureSignalMode).toBe('single');
  });

  it('keeps loaded memories intact during disconnected startup/profile saves while allowing explicit offline edits', () => {
    const f = fixture(); f.state.connected = false; f.state.bridgeReady = false;
    const memory = normalizeBandMemory({ '40m': { frequency: 7_250_000,
      radioPrefs: { mode: 'LSB', txDrive: 60 } } });
    f.state.bandMemory = memory;
    Object.assign(f.state, { vfoA: 14_200_000, dds: 14_200_000, mode: 'LSB', txDrive: 60 });
    f.api.scheduleRemoteSettingsSave(); f.tasks.at(-1)!();
    expect(f.state.bandMemory).toEqual(memory);
    expect(f.state.bandMemory['20m']).toBeUndefined();
    f.state.txDrive = 25; f.api.saveRadioPrefs();
    expect(normalizeBandMemory(JSON.parse(f.storage.get('bandMemory')!))['20m']?.radioPrefs.txDrive).toBe(25);
  });

  it('exports actual 11m, 40m and 80m recall messages for the native runtime contract test', () => {
    const result: Record<string, Array<{band: string; frequency: number; watts: number; mic: number; messages: string[]}>> = {};
    for (const backend of ['direct', 'p2']) {
      const f = fixture(), rate = backend === 'direct' ? 384000 : 192000;
      Object.assign(f.state, { vfoA: 3_899_000, vfoB: 3_899_000, dds: 3_899_000,
        sampleRate: rate, mode: 'LSB', txDrive: 4, txMicGainDb: 0,
        rxHeadphonesSupported: false, txMonitorSupported: false });
      f.api.saveRadioPrefs();
      f.state.bandMemory['40m'] = { frequency: 7_218_000,
        radioPrefs: normalizeRadioPrefs({ ...radioPrefsFromState(f.state), rxAntenna: 2, rxAttenuationDb: 10, sampleRate: rate, mode: 'LSB', txDrive: 5,
          txMicGainDb: 3, pureSignalAutoAttenuate: true }), displayPrefs: {}, displayZoom: 3 };
      f.state.bandMemory['11m'] = { frequency: 27_435_000,
        radioPrefs: normalizeRadioPrefs({ ...radioPrefsFromState(f.state), mode: 'LSB', txDrive: 3, txMicGainDb: -2 }),
        displayPrefs: {}, displayZoom: 5 };
      result[backend] = [];
      for (const [band, button, frequency, watts, mic] of [
        ['11m', '27385000', 27_435_000, 3, -2], ['40m', '7200000', 7_218_000, 5, 3],
        ['11m', '27385000', 27_435_000, 3, -2], ['80m', '3750000', 3_899_000, 4, 0],
        ['40m', '7200000', 7_218_000, 5, 3], ['80m', '3750000', 3_899_000, 4, 0],
      ] as const) {
        f.sent.length = 0;
        f.api.recallFrequencyEntryBand({ dataset: { freqBand: button, freqMode: 'LSB' } });
        const wire = f.sent.join('');
        expect(f.sent).toHaveLength(1);
        expect(wire).not.toContain('NaN');
        expect(wire).not.toContain('tx_puresignal_auto_attenuate:');
        expect(wire).not.toMatch(/tx_two_tone(?:_|:)/);
        expect(wire).toContain(`vfo:0,0,${frequency};`);
        expect(wire).toContain(`tx_drive:0,${watts};`);
        expect(wire).not.toContain('trx:0,true');
        result[backend]!.push({ band, frequency, watts, mic, messages: [...f.sent] });
      }
    }
    const wireFixture = '# backend\tband\tfrequency\twatts\tmicDb\tmessage1\n' + Object.entries(result).flatMap(([backend, steps]) =>
      steps.map(step => [backend, step.band, step.frequency, step.watts, step.mic, ...step.messages].join('\t'))).join('\n') + '\n';
    const path = new URL('./fixtures/managed-band-recall.tsv', import.meta.url);
    if (process.env.SATURN_UPDATE_BAND_FIXTURE === '1') writeFileSync(path, wireFixture);
    expect(wireFixture).toBe(readFileSync(path, 'utf8'));
  });

  it('keeps Legacy setters and omits unadvertised shared attenuation without dropping ordinary TX settings', () => {
    const f = fixture();
    f.context.managedPcm.status = () => ({ manualAttenuationSupported: false, autoAdaptationSupported: true });
    f.api.sendCurrentRadioPrefsToBridge(undefined, { restoreTx: true });
    expect(f.sent.join('')).not.toContain('tx_puresignal_attenuation:');
    expect(f.sent.join('')).toContain('tx_drive:0,10;');
    f.context.managedPcmSelected = () => false;
    f.sent.length = 0; f.api.sendCurrentRadioPrefsToBridge(undefined, { restoreTx: true });
    expect(f.sent.join('')).toContain('tx_puresignal_auto_attenuate:0,true;');
    expect(f.sent.join('')).toContain('tx_two_tone_freq1:0,700;');
  });

  it('builds shifted filters, attenuation, squelch and gate commands without keying', () => {
    const prefs = normalizeRadioPrefs({ mode: 'USB', filterLow: 100, filterHigh: 3000,
      rxFilterShiftHz: 250, rxAttenuationDb: 12, rxSsqlEnabled: true, rxSsqlThreshold: 42,
      txNoiseGateEnabled: true, txNoiseGateThresholdDb: -35 });
    const commands = buildAllRadioPrefsCommands(prefs);
    expect(commands).toContain('rx_filter_band:0,350,3250;');
    expect(commands).toContain('rx_attenuation:0,12;'); expect(commands).toContain('rx_ssql:0,true;');
    expect(commands).toContain('rx_ssql_threshold:0,42;');
    expect(commands).toContain('tx_noise_gate:0,true;'); expect(commands).toContain('tx_noise_gate_threshold:0,-35.0;');
    expect(commands.some(s => s.startsWith('trx:'))).toBe(false);
  });
});
