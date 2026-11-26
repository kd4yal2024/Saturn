// Exercise the shipping P2 entry point with real WDSP and no hardware.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import dgram from 'node:dgram'
import { once } from 'node:events'
import { mkdtemp, open } from 'node:fs/promises'
import net from 'node:net'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'

const [binary, wisdom] = process.argv.slice(2)
assert(binary && wisdom, 'Pass the release Bridge and an absolute path to host FFTW wisdom')
const bind = async port => {
  const listener = dgram.createSocket('udp4')
  listener.bind(port, '127.0.0.1')
  await once(listener, 'listening')
  return listener
}
const waitFor = async (test, label, budget = 180_000) => {
  const end = Date.now() + budget
  while (!(await test())) {
    assert(Date.now() < end, label)
    await sleep(20)
  }
}
const command = await bind(1024)
const ddc = await bind(1025)
const duc = await bind(1026)
const status = await bind(1027)
const rx = await bind(1035)
const reservedUdp = await bind(0)
const clientPort = reservedUdp.address().port
reservedUdp.close()
const reservedTcp = net.createServer()
reservedTcp.listen(0, '127.0.0.1')
await once(reservedTcp, 'listening')
const port = reservedTcp.address().port
await new Promise(resolve => reservedTcp.close(resolve))

let discovered = 0
let run = false
let mox = false
let stopSeen = false
let ddcRate = 48
const configuredRates = []
command.on('message', (packet, source) => {
  if (packet.length === 60 && packet[4] === 2) {
    const reply = Buffer.alloc(60)
    reply[4] = 2
    reply[11] = 5
    discovered++
    command.send(reply, source.port, '127.0.0.1')
  }
})
ddc.on('message', packet => {
  if (packet.length !== 1444 || packet[22] !== 24) return
  const rate = packet.readUInt16BE(18)
  if (ddcRate !== rate) {
    ddcRate = rate
    samples = Math.floor((performance.now() - started) * rate)
  }
  configuredRates.push(ddcRate)
})
status.on('message', packet => {
  if (packet.length !== 1444) return
  run = !!(packet[4] & 1)
  mox ||= !!(packet[4] & 2)
  stopSeen ||= discovered !== 0 && !run
})

const output = await mkdtemp(path.join(tmpdir(), 'saturn-legacy-p2-'))
const log = await open(path.join(output, 'bridge.log'), 'w')
const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('SATURN_')))
Object.assign(env, {
  SATURN_BRIDGE_TX_OWNER: 'legacy',
  SATURN_BRIDGE_RADIO_BACKEND: 'p2',
  SATURN_BRIDGE_RX_DDC_INDEX: '0',
  SATURN_BRIDGE_DDC0_SAMPLE_RATE_KHZ: '48',
  SATURN_BRIDGE_CLIENT_PORT: String(clientPort),
  SATURN_BRIDGE_TCI_PORT: String(port),
  SATURN_BRIDGE_STATE_DIR: output,
  SATURN_BRIDGE_SATP_STATUS_PATH: path.join(output, 'satp.json'),
  SATURN_BRIDGE_FFTW_WISDOM_PATH: wisdom,
  SATURN_REMOTE_TX_RF_ENABLED: '0',
})
const child = spawn(binary, [], { env, stdio: ['ignore', log.fd, log.fd] })
const exit = once(child, 'exit')
let ws
let sequence = 0
let samples = 0
const started = performance.now()
const sendIq = setInterval(() => {
  if (!run) {
    samples = Math.floor((performance.now() - started) * ddcRate)
    return
  }
  const due = Math.floor((performance.now() - started) * ddcRate)
  for (let burst = 0; samples + 238 <= due && burst < 12; burst++) {
    samples += 238
    const packet = Buffer.alloc(1444)
    packet.writeUInt32BE(sequence++, 0)
    packet.writeUInt16BE(24, 12)
    packet.writeUInt16BE(238, 14)
    for (let offset = 16; offset < packet.length; offset += 6) {
      packet[offset] = 0x01
      packet[offset + 3] = 0xfe
    }
    rx.send(packet, clientPort, '127.0.0.1')
  }
}, 4)
const iqRates = new Set()
let audioFrames = 0
try {
  await waitFor(async () => {
    assert.equal(child.exitCode, null, `Bridge exited. See ${output}`)
    const attempt = new WebSocket(`ws://127.0.0.1:${port}/`)
    attempt.binaryType = 'arraybuffer'
    const opened = await new Promise(resolve => {
      attempt.addEventListener('open', () => resolve(true), { once: true })
      attempt.addEventListener('error', () => resolve(false), { once: true })
    })
    if (opened) ws = attempt
    return opened
  }, `TCI did not accept a local client. See ${output}`)
  ws.addEventListener('message', ({ data }) => {
    if (!(data instanceof ArrayBuffer) || data.byteLength < 64) return
    const packet = new DataView(data)
    const stream = packet.getUint32(24, true)
    if (stream === 0) iqRates.add(packet.getUint32(4, true))
    if (stream === 1) audioFrames++
  })
  ws.send('iq_start:0;audio_start:0;')
  await waitFor(() => discovered > 0 && run && iqRates.has(48000) && audioFrames > 0,
    `Initial P2 discovery, RUN and audio were not observed. See ${output}`)
  ws.send('iq_samplerate:96000;')
  await waitFor(() => configuredRates.includes(96) && iqRates.has(96000),
    `P2 DDC geometry and TCI rate did not change. See ${output}`)
  assert.equal(mox, false)
  stopSeen = false
  child.kill('SIGTERM')
  const [code, signal] = await exit
  await waitFor(() => stopSeen, 'P2 shutdown must clear RUN', 1000)
  assert.equal(code, 0, `Bridge shutdown failed with ${signal}`)
  console.log(JSON.stringify({ discovered, configuredRates, iqRates: [...iqRates], audioFrames, mox, stopSeen, output }))
} finally {
  clearInterval(sendIq)
  ws?.close()
  if (child.exitCode === null) {
    child.kill('SIGTERM')
    const expired = await Promise.race([exit.then(() => false), sleep(4000, true, { ref: false })])
    if (expired) child.kill('SIGKILL')
  }
  for (const socket of [command, ddc, duc, status, rx]) socket.close()
  await log.close()
}
