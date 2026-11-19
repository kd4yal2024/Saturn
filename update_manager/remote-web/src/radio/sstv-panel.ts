type SstvStatus = {
  connection: number | null;
  txAvailable: boolean;
  txActive: boolean;
  txResult: string;
};

const ROBOT_WIDTH = 320;
const ROBOT_HEIGHT = 240;
const CHUNK_BYTES = 16_384;
const MAX_IMAGE_BYTES = 8 * 1024 * 1024;

function base64(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes));
}

function element<T extends HTMLElement>(id: string): T {
  return document.getElementById(id) as T;
}

export class SstvPanel {
  private readonly dialog = element<HTMLDialogElement>('sstv-panel');
  private readonly file = element<HTMLInputElement>('sstv-file');
  private readonly txPreview = element<HTMLCanvasElement>('sstv-preview');
  private readonly rxImage = element<HTMLCanvasElement>('sstv-image');
  private readonly prepare = element<HTMLButtonElement>('sstv-prepare');
  private readonly transmit = element<HTMLButtonElement>('sstv-transmit');
  private readonly stop = element<HTMLButtonElement>('sstv-stop');
  private readonly listen = element<HTMLButtonElement>('sstv-listen');
  private readonly save = element<HTMLButtonElement>('sstv-save');
  private readonly rxStatus = element('sstv-rx-status');
  private readonly txStatus = element('sstv-tx-status');
  private capability = false;
  private connection: number | null = null;
  private listening = false;
  private nextPoll = 0;
  private uploadDeadline = 0;
  private receiveDeadline = 0;
  private txId = 0;
  private imageRevision = 0;
  private imageSerial = 0;
  private rgb: Uint8Array | null = null;
  private preparing = false;
  private offset = 0;
  private durationMs = 0;
  private localTxStatus = '';
  private incoming: { serial: number; mode: string; width: number; height: number;
    bytes: Uint8Array; offset: number } | null = null;

  constructor(private readonly options: {
    send(command: string): void;
    status(): SstvStatus;
    start(id: number): boolean;
    stop(): void;
  }) {
    element('sstv-open').addEventListener('click', () => {
      if (!this.dialog.open) this.dialog.show();
      this.update();
      if (!this.capability && this.connection !== null) this.options.send('saturn_sstv:caps;');
    });
    element('sstv-close').addEventListener('click', () => this.dialog.close());
    this.dialog.addEventListener('close', () => {
      if (this.options.status().txActive) this.options.stop();
      if (this.listening) this.setListening(false);
      this.incoming = null;
      this.preparing = false;
      this.uploadDeadline = 0;
      this.receiveDeadline = 0;
      this.update();
    });
    this.listen.addEventListener('click', () => this.setListening(!this.listening));
    this.file.addEventListener('change', () => void this.preview());
    this.prepare.addEventListener('click', () => this.upload());
    this.transmit.addEventListener('click', () => {
      if (this.transmit.disabled) return;
      if (!this.options.start(this.txId)) {
        this.localTxStatus = 'TX is unavailable. Check Arm TX and the managed owner status.';
      }
      this.update();
    });
    this.stop.addEventListener('click', () => this.options.stop());
    this.save.addEventListener('click', () => this.rxImage.toBlob(blob => {
      if (!blob) return;
      const url = URL.createObjectURL(blob);
      const link = document.createElement('a');
      link.href = url;
      link.download = 'saturn-sstv.png';
      link.click();
      window.setTimeout(() => URL.revokeObjectURL(url), 5000);
    }));
  }

  update(): void {
    const status = this.options.status();
    if (status.connection !== this.connection) {
      this.connection = status.connection;
      this.capability = false;
      this.listening = false;
      this.incoming = null;
      this.imageSerial = 0;
      this.preparing = false;
      this.durationMs = 0;
      this.uploadDeadline = 0;
      this.receiveDeadline = 0;
      this.rxStatus.textContent = this.connection === null ? 'Connect to a managed Bridge as operator.'
        : 'Waiting for the Bridge SSTV capability.';
      this.localTxStatus = '';
      if (this.dialog.open && this.connection !== null) this.options.send('saturn_sstv:caps;');
    }
    if (!this.dialog.open) return;

    const now = performance.now();
    if (this.uploadDeadline && now >= this.uploadDeadline) {
      this.uploadDeadline = 0;
      this.preparing = false;
      this.localTxStatus = 'SSTV preparation timed out.';
    }
    if (this.receiveDeadline && now >= this.receiveDeadline) {
      this.receiveDeadline = 0;
      this.incoming = null;
      this.rxStatus.textContent = 'SSTV image transfer timed out.';
    }
    if (now >= this.nextPoll && this.capability) {
      this.nextPoll = now + 500;
      if (this.incoming === null && this.listening) this.options.send('saturn_sstv:status;');
      if (this.preparing && this.offset === this.rgb?.length) {
        this.options.send(`saturn_sstv:prepared,${this.txId};`);
      }
    }
    this.listen.disabled = !this.capability;
    this.listen.textContent = this.listening ? 'Stop receiving' : 'Start receiving';
    this.file.disabled = this.preparing || status.txActive;
    this.prepare.disabled = !this.capability || !this.rgb || this.preparing || status.txActive;
    this.transmit.disabled = !this.durationMs || !status.txAvailable || status.txActive;
    this.stop.disabled = !status.txActive;
    this.txStatus.textContent = status.txActive ? status.txResult
      : this.durationMs ? [
        `Robot 36 ready · ${(this.durationMs / 1000).toFixed(1)} s`,
        status.txAvailable ? status.txResult : 'TX needs USB or DIGU, managed PCM, and Arm TX.',
      ].filter(Boolean).join(' · ')
        : this.localTxStatus || status.txResult;
  }

  /** Handle only the messages on this panel's bounded transfers. */
  observe(command: string): void {
    if (!this.dialog.open) return;
    const [kind, ...args] = command.slice('saturn_sstv:'.length).split(',');
    if (kind === 'caps' && args[0] === 'robot36-v1') {
      this.capability = true;
      this.rxStatus.textContent = 'Ready to receive. Tune to an SSTV signal first.';
    } else if (kind === 'rx') {
      this.receiveStatus(args);
    } else if (kind === 'pixels') {
      this.receivePixels(args);
    } else if (kind === 'upload' && this.preparing && Number(args[0]) === this.txId) {
      const next = Number(args[1]);
      if (next !== Math.min(this.offset + CHUNK_BYTES, this.rgb?.length ?? 0)) return;
      this.offset = next;
      this.uploadDeadline = performance.now() + 5000;
      this.sendNextChunk();
    } else if (kind === 'prepared' && this.preparing && Number(args[0]) === this.txId) {
      const duration = Number(args[1]);
      if (!(Number.isSafeInteger(duration) && duration > 0 && duration < 42_000)) return;
      this.preparing = false;
      this.uploadDeadline = 0;
      this.durationMs = duration;
    } else if (kind === 'error') {
      const error = `SSTV Bridge response: ${args[1] || 'unavailable'}`;
      if (args[0] === 'upload' || args[0] === 'prepared') {
        this.localTxStatus = error;
        this.preparing = false;
        this.uploadDeadline = 0;
      } else {
        if (args[0] === 'listen') this.listening = false;
        this.rxStatus.textContent = error;
        this.incoming = null;
        this.receiveDeadline = 0;
      }
    }
    this.update();
  }

  private setListening(listening: boolean): void {
    this.listening = listening;
    this.incoming = null;
    this.receiveDeadline = 0;
    this.imageSerial = 0;
    this.options.send(listening ? 'saturn_sstv:listen;' : 'saturn_sstv:rxstop;');
    this.update();
  }

  private async preview(): Promise<void> {
    const revision = ++this.imageRevision;
    const file = this.file.files?.item(0);
    this.rgb = null;
    this.durationMs = 0;
    this.txPreview.hidden = true;
    this.localTxStatus = '';
    this.update();
    if (!file) return;
    if (file.size > MAX_IMAGE_BYTES) {
      this.localTxStatus = 'Choose an image up to 8 MB.';
      this.update();
      return;
    }
    try {
      const bitmap = await createImageBitmap(file);
      try {
        if (revision !== this.imageRevision) return;
        const ctx = this.txPreview.getContext('2d');
        if (!ctx) throw new Error('Image preview unavailable');
        const scale = Math.min(ROBOT_WIDTH / bitmap.width, ROBOT_HEIGHT / bitmap.height);
        const w = bitmap.width * scale, h = bitmap.height * scale;
        ctx.fillStyle = '#000';
        ctx.fillRect(0, 0, ROBOT_WIDTH, ROBOT_HEIGHT);
        ctx.drawImage(bitmap, (ROBOT_WIDTH - w) / 2, (ROBOT_HEIGHT - h) / 2, w, h);
        const rgba = ctx.getImageData(0, 0, ROBOT_WIDTH, ROBOT_HEIGHT).data;
        this.rgb = new Uint8Array(ROBOT_WIDTH * ROBOT_HEIGHT * 3);
        for (let i = 0, j = 0; j < this.rgb.length; i += 4, j += 3) {
          this.rgb[j] = rgba[i]!;
          this.rgb[j + 1] = rgba[i + 1]!;
          this.rgb[j + 2] = rgba[i + 2]!;
        }
        this.txPreview.hidden = false;
        this.localTxStatus = 'Picture loaded. Prepare Robot 36 on the Bridge.';
      } finally {
        bitmap.close();
      }
    } catch {
      if (revision === this.imageRevision) this.localTxStatus = 'Could not read this image.';
    }
    this.update();
  }

  private upload(): void {
    if (!this.rgb || this.prepare.disabled) return;
    this.txId++;
    this.offset = 0;
    this.durationMs = 0;
    this.preparing = true;
    this.uploadDeadline = performance.now() + 5000;
    this.localTxStatus = 'Preparing Robot 36 on the Bridge…';
    this.sendNextChunk();
    this.update();
  }

  private sendNextChunk(): void {
    if (!this.rgb || this.offset >= this.rgb.length) return;
    const next = this.rgb.subarray(this.offset, this.offset + CHUNK_BYTES);
    this.options.send(`saturn_sstv:upload,${this.txId},${this.offset},${base64(next)};`);
  }

  private receiveStatus(args: string[]): void {
    if (args[0] === 'stopped') {
      this.rxStatus.textContent = 'Receive stopped.';
    } else if (!this.listening) {
      return;
    } else if (args[0] === 'listening') {
      this.rxStatus.textContent = 'Listening for SSTV…';
    } else if (args[0] === 'receiving') {
      this.rxStatus.textContent = `Receiving ${args[1] || 'SSTV'}…`;
    } else if (args[0] === 'image') {
      const [serial, width, height, length] = [args[1], args[3], args[4], args[5]].map(Number) as [number, number, number, number];
      if (![serial, width, height, length].every(Number.isSafeInteger)
        || width < 1 || height < 1 || width > 800 || height > 640
        || length !== width * height * 3 || serial <= this.imageSerial || this.incoming) return;
      this.incoming = { serial, mode: args[2] || 'SSTV', width, height, bytes: new Uint8Array(length), offset: 0 };
      this.requestPixels();
    }
  }

  private requestPixels(): void {
    const image = this.incoming;
    if (!image) return;
    this.receiveDeadline = performance.now() + 5000;
    this.options.send(`saturn_sstv:read,${image.serial},${image.offset};`);
  }

  private receivePixels(args: string[]): void {
    const image = this.incoming;
    if (!image || Number(args[0]) !== image.serial || Number(args[1]) !== image.offset) return;
    const data = args[2] || '';
    if (data.length > Math.ceil(CHUNK_BYTES / 3) * 4) return;
    let bytes: string;
    try { bytes = atob(data); } catch { return; }
    if (bytes.length !== Math.min(CHUNK_BYTES, image.bytes.length - image.offset)) return;
    for (let i = 0; i < bytes.length; i++) image.bytes[image.offset + i] = bytes.charCodeAt(i);
    image.offset += bytes.length;
    if (image.offset < image.bytes.length) {
      this.requestPixels();
      return;
    }
    const ctx = this.rxImage.getContext('2d');
    if (ctx) {
      this.rxImage.width = image.width;
      this.rxImage.height = image.height;
      const frame = ctx.createImageData(image.width, image.height);
      for (let i = 0, j = 0; i < image.bytes.length; i += 3, j += 4) {
        frame.data[j] = image.bytes[i]!;
        frame.data[j + 1] = image.bytes[i + 1]!;
        frame.data[j + 2] = image.bytes[i + 2]!;
        frame.data[j + 3] = 255;
      }
      ctx.putImageData(frame, 0, 0);
      this.rxImage.hidden = false;
      this.save.disabled = false;
      this.rxStatus.textContent = `${image.mode} · ${image.width} × ${image.height}`;
    }
    this.imageSerial = image.serial;
    this.incoming = null;
    this.receiveDeadline = 0;
  }
}
