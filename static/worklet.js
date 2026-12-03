// Collects mic samples, converts to 16-bit PCM, and posts ~20 ms chunks to the page.
class PcmSender extends AudioWorkletProcessor {
  constructor() {
    super();
    this.chunk = Math.round(sampleRate / 50);
    this.buf = new Int16Array(this.chunk);
    this.n = 0;
    this.gain = 1;
    this.port.onmessage = (e) => { this.gain = e.data.gain; };
  }
  process(inputs) {
    const ch = inputs[0] && inputs[0][0];
    if (!ch) return true;
    let peak = 0;
    for (let i = 0; i < ch.length; i++) {
      let s = ch[i] * this.gain;
      if (s > 1) s = 1; else if (s < -1) s = -1;
      const a = Math.abs(s); if (a > peak) peak = a;
      this.buf[this.n++] = s * 32767;
      if (this.n === this.chunk) {
        this.port.postMessage({ pcm: this.buf.buffer, peak }, [this.buf.buffer]);
        this.buf = new Int16Array(this.chunk);
        this.n = 0;
      }
    }
    return true;
  }
}
registerProcessor('pcm-sender', PcmSender);
