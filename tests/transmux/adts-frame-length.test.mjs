import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { after, before } from "node:test";
import { pathToFileURL } from "node:url";
import { Worker } from "node:worker_threads";

import { build } from "esbuild";

const WORKER_TIMEOUT_MS = 10_000;

let tmpRoot;
let bundleUrl;

before(async () => {
  tmpRoot = await mkdtemp(join(tmpdir(), "wasp-hls-adts-"));
  const outfile = join(tmpRoot, "adts-test-bundle.mjs");
  await build({
    entryPoints: [
      join(process.cwd(), "tests/transmux/helpers/adts-test-entry.ts"),
    ],
    bundle: true,
    format: "esm",
    platform: "node",
    outfile,
    logLevel: "silent",
  });
  bundleUrl = pathToFileURL(outfile).href;
});

after(async () => {
  await rm(tmpRoot, { recursive: true, force: true });
});

/**
 * Parse ADTS frames in a worker, which is stopped if parsing does not end.
 * @param {"raw-aac" | "adts-parser"} kind
 * @param {Array<{ length: number, crc?: boolean }>} frames
 * @returns {Promise<number[] | null>} Output sample sizes, without headers.
 */
function parseInWorker(kind, frames) {
  const worker = new Worker(
    new URL("./helpers/adts-worker.mjs", import.meta.url),
    { workerData: { bundleUrl, kind, frames } },
  );
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      void worker.terminate();
      reject(new Error("ADTS parsing did not end"));
    }, WORKER_TIMEOUT_MS);
    worker.once("message", (result) => {
      clearTimeout(timeout);
      void worker.terminate();
      resolve(result);
    });
    worker.once("error", (err) => {
      clearTimeout(timeout);
      reject(err);
    });
  });
}

const LARGE_FRAMES = [100, 2047, 2048, 2049, 4096, 6000, 8191].map(
  (length) => ({ length }),
);

test("raw AAC keeps ADTS frames of 2048 bytes or more whole", async () => {
  assert.deepEqual(
    await parseInWorker("raw-aac", LARGE_FRAMES),
    LARGE_FRAMES.map(({ length }) => length - 7),
  );
});

test("raw AAC stops at an ADTS frame announcing no payload", async () => {
  for (const bad of [{ length: 0 }, { length: 7 }, { length: 9, crc: true }]) {
    assert.deepEqual(
      await parseInWorker("raw-aac", [{ length: 100 }, bad, { length: 100 }]),
      [93],
      JSON.stringify(bad),
    );
  }
});

test("ADTS parser keeps ADTS frames of 2048 bytes or more whole", async () => {
  assert.deepEqual(
    await parseInWorker("adts-parser", LARGE_FRAMES),
    LARGE_FRAMES.map(({ length }) => length - 7),
  );
});

test("ADTS parser stops at an ADTS frame announcing no payload", async () => {
  for (const bad of [{ length: 0 }, { length: 7 }, { length: 9, crc: true }]) {
    assert.deepEqual(
      await parseInWorker("adts-parser", [
        { length: 100 },
        bad,
        { length: 100 },
      ]),
      [93],
      JSON.stringify(bad),
    );
  }
});
