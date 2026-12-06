// Runs one ADTS scenario in a worker, so the test can stop it if parsing
// never ends.
import { parentPort, workerData } from "node:worker_threads";

const { bundleUrl, kind, frames } = workerData;
const { Transmuxer, AdtsPacketParser } = await import(bundleUrl);

/**
 * Build one ADTS frame (AAC LC, 44.1kHz, stereo) whose header announces
 * `length` bytes, header included. At least the header is written, even if
 * `length` is smaller.
 * @param {{ length: number, crc?: boolean }} frame
 * @returns {Uint8Array}
 */
function buildFrame({ length, crc = false }) {
  const headerSize = crc ? 9 : 7;
  const bytes = new Uint8Array(Math.max(length, headerSize));
  bytes[0] = 0xff;
  bytes[1] = crc ? 0xf0 : 0xf1;
  bytes[2] = 0x50;
  bytes[3] = 0x80 | ((length >> 11) & 0x03);
  bytes[4] = (length >> 3) & 0xff;
  bytes[5] = ((length & 0x07) << 5) | 0x1f;
  bytes[6] = 0xfc;
  return bytes;
}

/**
 * @param {Uint8Array[]} parts
 * @returns {Uint8Array}
 */
function concat(parts) {
  const out = new Uint8Array(parts.reduce((acc, p) => acc + p.length, 0));
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

/**
 * Return the sample sizes of every `trun` box found in `moof` > `traf`.
 * @param {Uint8Array} data
 * @returns {number[]}
 */
function readTrunSampleSizes(data) {
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  const sizes = [];
  const walk = (start, end) => {
    let offset = start;
    while (offset + 8 <= end) {
      const size = view.getUint32(offset);
      const name = String.fromCharCode(
        ...data.subarray(offset + 4, offset + 8),
      );
      if (size < 8 || offset + size > end) {
        throw new Error(`Invalid box size ${size} for "${name}"`);
      }
      if (name === "moof" || name === "traf") {
        walk(offset + 8, offset + size);
      } else if (name === "trun") {
        const flags = view.getUint32(offset + 8) & 0xffffff;
        const count = view.getUint32(offset + 12);
        let pos = offset + 16;
        if (flags & 0x01) pos += 4;
        if (flags & 0x04) pos += 4;
        if (!(flags & 0x200)) {
          throw new Error("trun without sample sizes");
        }
        for (let i = 0; i < count; i++) {
          if (flags & 0x100) pos += 4;
          sizes.push(view.getUint32(pos));
          pos += 4;
          if (flags & 0x400) pos += 4;
          if (flags & 0x800) pos += 4;
        }
      }
      offset += size;
    }
  };
  walk(0, data.length);
  return sizes;
}

const input = concat(frames.map(buildFrame));
if (kind === "raw-aac") {
  const result = new Transmuxer().transmuxSegment(input);
  parentPort.postMessage(
    result === null ? null : readTrunSampleSizes(result.data),
  );
} else {
  const parsed = new AdtsPacketParser().parsePacket({
    type: "audio",
    pts: 0,
    dts: 0,
    data: input,
  });
  parentPort.postMessage(parsed.map((frame) => frame.data.length));
}
