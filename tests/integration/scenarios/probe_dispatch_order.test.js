import { expect, it } from "vitest";
import EmbeddedWasm from "../../../build/embedded/wasm.js";
import initializeWasm, {
  Dispatcher,
  JsTimeRanges,
  MediaSourceReadyState,
  MediaObservation,
  PlaybackTickReason,
  MediaType,
  SegmentParsingErrorCode,
  PushedSegmentErrorCode,
} from "../../../build/es6/wasm/js/index.js";

// Keep host callbacks synchronous, like the real WASM bindings. Network and MSE
// completions are delivered explicitly after the dispatcher has returned.
async function createProbeHarness({
  audioInit = false,
  videoInit = false,
  singleTrack = false,
  audioDuration = 4,
  mediaDuration = 12,
  mediaOffset = 2,
  observeBeforeReady = false,
  failAppend,
} = {}) {
  const requests = [];
  const resources = new Map();
  const resourceUrls = new Map();
  const buffers = new Map();
  const appends = [];
  const removals = [];
  const offsets = [];
  const seeks = [];
  const rebufferingEvents = [];
  const errors = [];
  let ended = 0;
  let mediaCommandNumber = 0;
  let nextResource = 1;
  let nextBuffer = 1;
  const bindings = new Proxy(
    {
      fetch(url) {
        const id = requests.length + 1;
        requests.push({ id, url, finished: false, aborted: false });
        return id;
      },
      abortRequest(id) {
        requests.find((request) => request.id === id).aborted = true;
        return true;
      },
      getResourceData: (id) => resources.get(id),
      freeResource: (id) => resources.delete(id),
      isTypeSupported: () => true,
      inspectSegment(id) {
        const audio = resourceUrls.get(id).includes("-audio");
        return {
          value: {
            mediaType: audio ? MediaType.Audio : MediaType.Video,
            mimeType: audio ? "audio/mp4" : "video/mp4",
            codec: audio ? "mp4a.40.2" : "avc1.42E01E",
          },
        };
      },
      addSourceBuffer(mediaType) {
        const id = nextBuffer++;
        buffers.set(id, { mediaType, pending: [], end: mediaOffset });
        return { value: id };
      },
      appendBuffer(bufferId, resourceId, isInit, hints) {
        const url = resourceUrls.get(resourceId);
        const buffer = buffers.get(bufferId);
        const fetches = requests
          .filter((request) => !request.aborted)
          .map((request) => request.url);
        const append = {
          url,
          resourceId,
          bufferId,
          isInit,
          hints: { ...hints },
          fetches,
        };
        appends.push(append);
        if (failAppend?.(append)) {
          return {
            errorCode: SegmentParsingErrorCode.TransmuxerError,
            description: "Injected preparation failure",
          };
        }
        buffer.pending.push(resourceId);
        const index = /-(\d+)\.ts$/.exec(url)?.[1];
        if (index === undefined) return { value: undefined };
        const duration =
          buffer.mediaType === MediaType.Audio ? audioDuration : 4;
        const start = Number(index) * duration + mediaOffset;
        buffer.end = start + duration;
        return {
          value: {
            start: { hi: 0, lo: start },
            end: { hi: 0, lo: start + duration },
            timescale: 1,
          },
        };
      },
      removeBuffer(bufferId, start, end) {
        removals.push({ bufferId, start, end });
        return { value: true };
      },
      setMediaOffset: (offset) => offsets.push(offset),
      seek(position) {
        seeks.push(position);
        return ++mediaCommandNumber;
      },
      startRebuffering() {
        rebufferingEvents.push("start");
        mediaCommandNumber++;
      },
      stopRebuffering() {
        rebufferingEvents.push("stop");
        mediaCommandNumber++;
      },
      endOfStream() {
        ended++;
        return { value: true };
      },
      monotonicNow: () => 1000,
      getRandom: () => 0.5,
      timer: () => 1,
    },
    {
      get(target, key) {
        if (key in target) return target[key];
        if (String(key).startsWith("send"))
          return (...args) => errors.push({ key, args });
        return () => ({ value: true });
      },
    },
  );
  await initializeWasm(
    await (await fetch(EmbeddedWasm)).arrayBuffer(),
    bindings,
  );
  const dispatcher = new Dispatcher(1_000_000);

  function finish(suffix, body = "media", { obsolete = false } = {}) {
    const request = requests.find(
      (request) =>
        !request.finished &&
        (obsolete || !request.aborted) &&
        request.url.endsWith(suffix),
    );
    expect(request, `pending request for ${suffix}`).toBeDefined();
    request.finished = true;
    const id = nextResource++;
    resources.set(id, new TextEncoder().encode(body));
    resourceUrls.set(id, request.url);
    dispatcher.on_request_finished(
      request.id,
      id,
      body.length,
      request.url,
      100,
    );
    return id;
  }

  function start(name = "first", { directMedia = false } = {}) {
    dispatcher.load_content(
      `https://example.com/${name}-${directMedia ? "video" : "master"}.m3u8`,
    );
    if (!directMedia) {
      finish(
        `${name}-master.m3u8`,
        singleTrack
          ? `#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\n${name}-video.m3u8\n`
          : `#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",DEFAULT=YES,URI="${name}-audio.m3u8"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,AUDIO="audio"\n${name}-video.m3u8\n`,
      );
    }
    for (const type of singleTrack ? ["video"] : ["video", "audio"]) {
      const duration = type === "audio" ? audioDuration : 4;
      const init =
        type === "video" && videoInit
          ? `#EXT-X-MAP:URI="${name}-video-initA.mp4"\n`
          : type === "audio" && audioInit
            ? `#EXT-X-MAP:URI="${name}-audio-init.mp4"\n`
            : "";
      const segments = Array.from(
        { length: mediaDuration / duration },
        (_, index) => {
          const map =
            type === "video" && videoInit && (index === 2 || index === 3)
              ? `#EXT-X-MAP:URI="${name}-video-init${index === 2 ? "B" : "C"}.mp4"\n`
              : "";
          return `${index * duration === 8 ? "#EXT-X-DISCONTINUITY\n" : ""}${map}#EXTINF:${duration},\n${name}-${type}-${index}.ts\n`;
        },
      ).join("");
      finish(
        `${name}-${type}.m3u8`,
        `#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:${duration}\n${init}${segments}#EXT-X-ENDLIST\n`,
      );
    }
    dispatcher.on_media_source_state_change(MediaSourceReadyState.Open);
    const videoProbe = finish(
      videoInit ? `${name}-video-initA.mp4` : `${name}-video-0.ts`,
    );
    if (singleTrack) return { videoProbe };
    expect(
      appends.filter((append) => append.resourceId === videoProbe),
    ).toEqual([]);
    if (observeBeforeReady) {
      dispatcher.on_playback_tick(
        new MediaObservation(
          PlaybackTickReason.RegularInterval,
          0,
          0,
          new JsTimeRanges([]),
          true,
          false,
          false,
          12,
          undefined,
          undefined,
          mediaCommandNumber,
        ),
      );
    }
    const audioProbe = finish(
      `${name}-audio-${audioInit ? "init.mp4" : "0.ts"}`,
    );
    return { videoProbe, audioProbe };
  }

  function completeAppends(ranges) {
    for (const [id, buffer] of buffers) {
      while (buffer.pending.length) {
        buffer.pending.shift();
        dispatcher.on_source_buffer_update(
          id,
          new JsTimeRanges(
            new Float64Array(ranges ?? [mediaOffset, buffer.end]),
          ),
        );
      }
    }
  }
  return {
    dispatcher,
    start,
    finish,
    completeAppends,
    requests,
    resources,
    appends,
    removals,
    offsets,
    seeks,
    rebufferingEvents,
    errors,
    buffers,
    get mediaCommandNumber() {
      return mediaCommandNumber;
    },
    get ended() {
      return ended;
    },
  };
}

it.each([
  { audioInit: false, singleTrack: false },
  { audioInit: true, singleTrack: false },
  { audioInit: false, singleTrack: true },
])(
  "preserves probe reuse and continuity (audio init: $audioInit, single track: $singleTrack)",
  async ({ audioInit, singleTrack }) => {
    const ctx = await createProbeHarness({ audioInit, singleTrack });
    try {
      const { videoProbe, audioProbe } = ctx.start();
      const video = ctx.appends.find(
        (append) => append.resourceId === videoProbe,
      );
      if (singleTrack) {
        expect(video.fetches).toContain("https://example.com/first-video-1.ts");
      }
      // The host consumes the bytes synchronously. Pending appends must not
      // keep the original downloaded resources alive.
      expect(ctx.resources.has(videoProbe)).toBe(false);
      expect(ctx.resources.has(audioProbe)).toBe(false);
      expect(ctx.offsets).toEqual(audioInit || singleTrack ? [2] : [2, 2]);
      ctx.completeAppends();
      expect(ctx.resources.has(videoProbe)).toBe(false);
      expect(ctx.resources.has(audioProbe)).toBe(false);

      if (audioInit) ctx.finish("first-audio-0.ts");
      for (const type of singleTrack ? ["video"] : ["video", "audio"]) {
        ctx.finish(`first-${type}-1.ts`);
        ctx.finish(`first-${type}-2.ts`);
      }
      for (const type of singleTrack ? ["video"] : ["video", "audio"]) {
        const media = ctx.appends.filter(
          (append) =>
            append.url.includes(`-${type}-`) && append.url.endsWith(".ts"),
        );
        expect(media.map((append) => append.url.split("/").at(-1))).toEqual(
          [0, 1, 2].map((index) => `first-${type}-${index}.ts`),
        );
        expect(media[1].hints).toMatchObject({
          baseDecodeTimeStartLo: 6,
          baseDecodeTimeStartTimescale: 1,
          resetTransmuxerState: false,
        });
        expect(media[2].hints.resetTransmuxerState).toBe(true);
      }
      expect(ctx.ended).toBe(0);
      ctx.completeAppends();
      expect(ctx.ended).toBeGreaterThan(0);
      expect(ctx.errors).toEqual([]);
      expect(ctx.resources.size).toBe(0);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each([
  { singleTrack: true, audioInit: false },
  { singleTrack: false, audioInit: false },
  { singleTrack: false, audioInit: true },
])(
  "stops after one append error and can reload (single track: $singleTrack, audio init: $audioInit)",
  async ({ singleTrack, audioInit }) => {
    let fail = true;
    const ctx = await createProbeHarness({
      singleTrack,
      audioInit,
      failAppend: (append) =>
        fail && (singleTrack || append.url.includes("-audio-")),
    });
    try {
      const { videoProbe, audioProbe } = ctx.start();
      expect(ctx.errors).toHaveLength(1);
      expect(ctx.appends).toHaveLength(1);
      expect(ctx.appends[0].resourceId).toBe(
        singleTrack ? videoProbe : audioProbe,
      );
      expect(ctx.resources.size).toBe(0);
      expect(ctx.ended).toBe(0);
      const staleRequests = ctx.requests.filter(
        (request) => request.aborted && !request.finished,
      );
      for (const request of staleRequests)
        ctx.finish(request.url.split("/").at(-1), "late data", {
          obsolete: true,
        });
      expect(ctx.resources.size).toBe(0);
      expect(ctx.appends).toHaveLength(1);

      fail = false;
      ctx.start("reload");
      expect(
        ctx.appends.slice(1).every((append) => append.url.includes("/reload-")),
      ).toBe(true);
      ctx.completeAppends();
      ctx.dispatcher.stop();
      expect(ctx.resources.size).toBe(0);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each([0, 2, 100])("quota removal, offset %s", async (mediaOffset) => {
  const ctx = await createProbeHarness({
    singleTrack: true,
    mediaDuration: 40,
    mediaOffset,
  });
  const mediaRanges = (values) => values.map((value) => value + mediaOffset);
  const observe = (ranges) =>
    ctx.dispatcher.on_playback_tick(
      new MediaObservation(
        PlaybackTickReason.RegularInterval,
        mediaOffset,
        4,
        new JsTimeRanges(new Float64Array(ranges)),
        true,
        false,
        false,
        mediaOffset + 40,
        undefined,
        new JsTimeRanges(new Float64Array(ranges)),
        ctx.mediaCommandNumber,
      ),
    );
  const requestsFor = (suffix) =>
    ctx.requests.filter((request) => request.url.endsWith(suffix));
  try {
    ctx.start();
    ctx.completeAppends();
    for (let index = 1; index < 8; index++) {
      ctx.finish(`first-video-${index}.ts`);
      ctx.completeAppends();
    }
    observe(mediaRanges([0, 32]));
    ctx.dispatcher.set_buffer_goal(5);
    // The 4-8s segment loses its prefix; its old 6-8s data remains.
    observe(mediaRanges([0, 4, 6, 32]));
    expect(requestsFor("first-video-1.ts")).toHaveLength(2);
    ctx.finish("first-video-1.ts");
    const [bufferId, buffer] = [...ctx.buffers][0];
    buffer.pending.length = 0;
    ctx.dispatcher.on_append_buffer_error(
      bufferId,
      PushedSegmentErrorCode.BufferFull,
      new JsTimeRanges(new Float64Array(mediaRanges([0, 4, 6, 32]))),
    );
    expect(ctx.removals).toEqual([
      // Media before playlist 0 is also old data. It is empty for small offsets.
      ...(mediaOffset > 10
        ? [{ bufferId, start: 0, end: mediaOffset - 10 }]
        : []),
      { bufferId, start: mediaOffset + 15, end: Number.MAX_VALUE },
    ]);
    expect(ctx.errors).toEqual([]);
    // An empty prefix removal is skipped. Complete the sent removals.
    for (const removal of ctx.removals) {
      ctx.dispatcher.on_source_buffer_update(
        removal.bufferId,
        new JsTimeRanges(new Float64Array(mediaRanges([0, 4, 6, 12]))),
      );
    }
    observe(mediaRanges([0, 4, 6, 12]));
    expect(requestsFor("first-video-1.ts")).toHaveLength(3);
    ctx.finish("first-video-1.ts");
    ctx.completeAppends();
    observe(mediaRanges([0, 8]));
    expect(requestsFor("first-video-1.ts")).toHaveLength(3);
    expect(ctx.errors).toEqual([]);
    expect(ctx.resources.size).toBe(0);
  } finally {
    ctx.dispatcher.stop();
    ctx.dispatcher.free();
  }
});

it("requests a cancelled initialization again when recovery resumes after the failed segment", async () => {
  const ctx = await createProbeHarness({
    singleTrack: true,
    videoInit: true,
    mediaDuration: 40,
  });
  const observe = (
    position,
    ranges,
    reason = PlaybackTickReason.RegularInterval,
  ) =>
    ctx.dispatcher.on_playback_tick(
      new MediaObservation(
        reason,
        position,
        4,
        new JsTimeRanges(new Float64Array(ranges)),
        true,
        false,
        false,
        42,
        undefined,
        new JsTimeRanges(new Float64Array(ranges)),
        ctx.mediaCommandNumber,
      ),
    );
  try {
    ctx.start();
    ctx.finish("first-video-0.ts");
    ctx.completeAppends();
    for (let index = 1; index < 8; index++) {
      if (index === 2) ctx.finish("first-video-initB.mp4");
      if (index === 3) ctx.finish("first-video-initC.mp4");
      ctx.finish(`first-video-${index}.ts`);
      ctx.completeAppends();
    }
    observe(2, [2, 34]);
    ctx.dispatcher.set_buffer_goal(9);
    // Playlist 4-6s and 8-10s disappear. Queue their media and init appends again.
    const ranges = [2, 6, 8, 10, 12, 34];
    observe(2, ranges);
    ctx.finish("first-video-initA.mp4");
    ctx.finish("first-video-1.ts");
    ctx.finish("first-video-initB.mp4");
    ctx.finish("first-video-2.ts");
    const [bufferId, buffer] = [...ctx.buffers][0];
    // Init A completes, but its media append is still pending. Seek to playlist 9s.
    buffer.pending.shift();
    ctx.dispatcher.on_source_buffer_update(
      bufferId,
      new JsTimeRanges(new Float64Array(ranges)),
    );
    observe(11, ranges, PlaybackTickReason.Seeking);
    // Media A fails; init B and media B are cancelled before running.
    buffer.pending.length = 0;
    ctx.dispatcher.on_append_buffer_error(
      bufferId,
      PushedSegmentErrorCode.BufferFull,
      new JsTimeRanges(new Float64Array(ranges)),
    );
    const requestCount = ctx.requests.length;
    // Playlist 9s minus 10s is media 1s, so media 0-1s is removed too.
    expect(ctx.removals).toEqual([
      { bufferId, start: 0, end: 1 },
      { bufferId, start: 30, end: Number.MAX_VALUE },
    ]);
    const afterCleanup = [2, 6, 8, 10, 12, 30];
    for (const removal of ctx.removals) {
      ctx.dispatcher.on_source_buffer_update(
        removal.bufferId,
        new JsTimeRanges(new Float64Array(afterCleanup)),
      );
    }
    observe(11, afterCleanup);
    expect(
      ctx.requests
        .slice(requestCount)
        .map((request) => request.url.split("/").at(-1)),
    ).toEqual(["first-video-initB.mp4"]);
    ctx.finish("first-video-initB.mp4");
    expect(ctx.requests.at(-1).url).toMatch(/first-video-2\.ts$/);
    ctx.finish("first-video-2.ts");
    ctx.completeAppends();
    expect(ctx.errors).toEqual([]);
    expect(ctx.resources.size).toBe(0);
  } finally {
    ctx.dispatcher.stop();
    ctx.dispatcher.free();
  }
});

// Exercise the selector through Dispatcher, including the initially corrected inventory bounds.
it.each([
  { missingTail: false, fillsHole: false },
  { missingTail: false, fillsHole: true },
  { missingTail: true, fillsHole: false },
  { missingTail: true, fillsHole: true },
])(
  "reconsiders initial partial coverage after a seek: %j",
  async ({ missingTail, fillsHole }) => {
    const ctx = await createProbeHarness({
      singleTrack: true,
      mediaDuration: 40,
    });
    const observe = (
      position,
      ranges,
      reason = PlaybackTickReason.RegularInterval,
    ) => {
      ctx.dispatcher.on_playback_tick(
        new MediaObservation(
          reason,
          position,
          4,
          new JsTimeRanges(new Float64Array(ranges)),
          true,
          false,
          false,
          42,
          undefined,
          new JsTimeRanges(new Float64Array(ranges)),
          ctx.mediaCommandNumber,
        ),
      );
    };
    const count = () =>
      ctx.requests.filter((r) => r.url.endsWith("first-video-2.ts")).length;
    try {
      ctx.start();
      ctx.completeAppends();
      ctx.finish("first-video-1.ts");
      ctx.completeAppends();
      // Segment 2 covers playlist 8-12s, or media 10-14s.
      // Its first reported result is already missing either its prefix or its tail.
      for (let i = 2; i < 8; i++) {
        ctx.finish(`first-video-${i}.ts`);
        ctx.completeAppends(
          missingTail
            ? [2, 12, 14, (i + 1) * 4 + 2]
            : [2, 10, 12, (i + 1) * 4 + 2],
        );
      }
      const partial = missingTail ? [2, 12, 14, 34] : [2, 10, 12, 34];
      observe(15, partial);
      expect(count()).toBe(1);
      ctx.dispatcher.set_buffer_goal(4);
      observe(6, partial, PlaybackTickReason.Seeking);
      observe(6.5, partial);
      expect(count()).toBe(2);
      ctx.finish("first-video-2.ts");
      const afterRetry = fillsHole ? [2, 34] : partial;
      ctx.completeAppends(afterRetry);
      for (let i = 0; i < 10; i++) observe(6.5, afterRetry);
      expect(count()).toBe(2);
      // A new seek can reconsider the same missing data again.
      observe(6.5, afterRetry, PlaybackTickReason.Seeking);
      expect(count()).toBe(fillsHole ? 2 : 3);
      expect(ctx.errors).toEqual([]);
      expect(ctx.resources.size).toBe(0);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each([0, 2, 100])("seek positions, offset %s", async (mediaOffset) => {
  const ctx = await createProbeHarness({
    singleTrack: true,
    mediaDuration: 40,
    mediaOffset,
  });
  const ranges = [0.5, 4, 5, 32].map((position) => position + mediaOffset);
  const observe = (
    position,
    reason = PlaybackTickReason.RegularInterval,
    seeking = false,
    lastMediaCommandNumber = ctx.mediaCommandNumber,
  ) =>
    ctx.dispatcher.on_playback_tick(
      new MediaObservation(
        reason,
        position + mediaOffset,
        4,
        new JsTimeRanges(new Float64Array(ranges)),
        false,
        seeking,
        false,
        mediaOffset + 40,
        undefined,
        new JsTimeRanges(new Float64Array(ranges)),
        lastMediaCommandNumber,
      ),
    );
  const noPendingWork = () => {
    expect(
      ctx.requests.filter((request) => !request.finished && !request.aborted),
    ).toEqual([]);
    for (const buffer of ctx.buffers.values())
      expect(buffer.pending).toEqual([]);
  };
  try {
    ctx.start();
    ctx.completeAppends();
    for (let index = 1; index < 8; index++) {
      ctx.finish(`first-video-${index}.ts`);
      ctx.completeAppends();
    }
    ctx.dispatcher.set_buffer_goal(4);
    noPendingWork();
    const beforeSeek = ctx.mediaCommandNumber;
    observe(0);
    expect(ctx.seeks).toEqual([mediaOffset + 0.51]);
    for (const reason of [
      PlaybackTickReason.CanPlay,
      PlaybackTickReason.Playing,
      PlaybackTickReason.CanPlayThrough,
      PlaybackTickReason.Requested,
      PlaybackTickReason.Seeked,
    ]) {
      observe(0, reason, false, beforeSeek);
    }
    expect(ctx.seeks).toEqual([mediaOffset + 0.51]);
    noPendingWork();

    // A snapshot after the command makes its actual position authoritative.
    observe(0.51, PlaybackTickReason.Requested, true);
    observe(0.51, PlaybackTickReason.Seeked);
    const beforeSecondSeek = ctx.mediaCommandNumber;
    observe(3.9);
    expect(ctx.seeks).toEqual([mediaOffset + 0.51, mediaOffset + 5.01]);
    observe(3.9, PlaybackTickReason.Requested, false, beforeSecondSeek);
    expect(ctx.seeks).toEqual([mediaOffset + 0.51, mediaOffset + 5.01]);
    // An adjusted browser position is authoritative; an exact target match is unnecessary.
    observe(5.02, PlaybackTickReason.Requested, true);
    noPendingWork();
    expect(ctx.seeks).toEqual([mediaOffset + 0.51, mediaOffset + 5.01]);
    expect(ctx.errors).toEqual([]);
  } finally {
    ctx.dispatcher.stop();
    ctx.dispatcher.free();
  }
});

function observeBuffers(
  ctx,
  position,
  combined,
  audio,
  video,
  {
    reason = PlaybackTickReason.Requested,
    lastMediaCommandNumber = ctx.mediaCommandNumber,
    seeking = false,
    readyState = 4,
    duration = Number.MAX_VALUE,
  } = {},
) {
  const ranges = (bounds) =>
    bounds === undefined
      ? undefined
      : new JsTimeRanges(new Float64Array(bounds));
  ctx.dispatcher.on_playback_tick(
    new MediaObservation(
      reason,
      position,
      readyState,
      ranges(combined),
      false,
      seeking,
      false,
      duration,
      ranges(audio),
      ranges(video),
      lastMediaCommandNumber,
    ),
  );
}

it.each([0, 100])(
  "resumes before a hole, then jumps within 0.5 seconds, offset %s",
  async (mediaOffset) => {
    const ctx = await createProbeHarness({ mediaDuration: 40, mediaOffset });
    const mediaRanges = (bounds) => bounds.map((value) => value + mediaOffset);
    const common = mediaRanges([0, 4, 12, 32]);
    // The media-element snapshot still reports a shorter first range.
    const stale = mediaRanges([0, 2.1, 12, 32]);
    const observe = (position, options) =>
      observeBuffers(
        ctx,
        position + mediaOffset,
        stale,
        common,
        common,
        options,
      );
    try {
      ctx.start();
      ctx.completeAppends();
      for (let index = 1; index < 8; index++) {
        ctx.finish(`first-video-${index}.ts`);
        ctx.finish(`first-audio-${index}.ts`);
        ctx.completeAppends();
      }
      ctx.dispatcher.set_buffer_goal(4);
      expect(ctx.rebufferingEvents).toEqual(["start"]);

      // Two seconds cannot satisfy the normal three-second resume threshold.
      observe(2);
      expect(ctx.rebufferingEvents).toEqual(["start", "stop"]);
      for (const position of [2, 2, 3, 3.49]) observe(position);
      expect(ctx.rebufferingEvents).toEqual(["start", "stop"]);
      expect(ctx.seeks).toEqual([]);

      const beforeJump = ctx.mediaCommandNumber;
      observe(3.5);
      expect(ctx.seeks).toEqual([mediaOffset + 12.01]);
      expect(ctx.rebufferingEvents).toEqual(["start", "stop", "start"]);
      // An older snapshot must neither resume playback nor cause another jump.
      for (let index = 0; index < 3; index++) {
        observe(2, { lastMediaCommandNumber: beforeJump });
      }
      expect(ctx.seeks).toEqual([mediaOffset + 12.01]);
      expect(ctx.rebufferingEvents).toEqual(["start", "stop", "start"]);

      observe(12.01);
      expect(ctx.rebufferingEvents).toEqual(["start", "stop", "start", "stop"]);
      expect(ctx.errors).toEqual([]);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each(
  [false, true].flatMap((singleTrack) =>
    [0, 100].flatMap((mediaOffset) =>
      [false, true].map((hasHole) => ({ singleTrack, mediaOffset, hasHole })),
    ),
  ),
)(
  "recovers after loading completes and keeps final frames playing: %j",
  async ({ singleTrack, mediaOffset, hasHole }) => {
    const ctx = await createProbeHarness({
      singleTrack,
      mediaOffset,
      mediaDuration: 20,
    });
    const ranges = (hasHole ? [0, 4, 8, 20] : [0, 19.95]).map(
      (position) => position + mediaOffset,
    );
    const observe = (position) =>
      observeBuffers(
        ctx,
        position + mediaOffset,
        ranges,
        singleTrack ? undefined : ranges,
        ranges,
        { readyState: 2, duration: 20 + mediaOffset },
      );
    try {
      ctx.start();
      ctx.completeAppends();
      for (let index = 1; index < 5; index++) {
        ctx.finish(`first-video-${index}.ts`);
        if (!singleTrack) ctx.finish(`first-audio-${index}.ts`);
        ctx.completeAppends();
      }
      expect(ctx.ended).toBeGreaterThan(0);
      expect(ctx.rebufferingEvents).toEqual(["start"]);

      if (hasHole) {
        observe(2);
        observe(3.49);
        expect(ctx.seeks).toEqual([]);
        expect(ctx.rebufferingEvents).toEqual(["start", "stop"]);

        observe(3.5);
        expect(ctx.seeks).toEqual([8.01 + mediaOffset]);
        expect(ctx.rebufferingEvents).toEqual(["start", "stop", "start"]);
        observe(8.01);
        expect(ctx.rebufferingEvents).toEqual([
          "start",
          "stop",
          "start",
          "stop",
        ]);
      } else {
        // The buffer ends before duration, but the final frames can still play.
        observe(19.9);
        observe(19.9);
        expect(ctx.seeks).toEqual([]);
        expect(ctx.rebufferingEvents).toEqual(["start", "stop"]);
      }
      expect(
        ctx.requests.filter((request) => !request.finished && !request.aborted),
      ).toEqual([]);
      expect(ctx.errors).toEqual([]);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each(
  [false, true].flatMap((directMedia) =>
    [false, true].map((buffered) => ({ directMedia, buffered })),
  ),
)(
  "keeps an in-flight request after a seek only if it is still next: %j",
  async ({ directMedia, buffered }) => {
    const ctx = await createProbeHarness({
      mediaDuration: 40,
      mediaOffset: 0,
      singleTrack: true,
    });
    const observe = (position, ranges, reason = PlaybackTickReason.Requested) =>
      observeBuffers(ctx, position, ranges, undefined, ranges, {
        reason,
        duration: 40,
        lastMediaCommandNumber: ctx.mediaCommandNumber,
      });
    try {
      ctx.start("first", { directMedia });
      ctx.completeAppends();
      for (let index = 1; index < 8; index++) {
        ctx.finish(`first-video-${index}.ts`);
        ctx.completeAppends();
        if (index === 5) observe(20, [0, 24]);
      }
      observe(24, [0, 32]);
      const extension = ctx.requests.find((r) =>
        r.url.endsWith("first-video-8.ts"),
      );
      expect(extension).toMatchObject({ finished: false, aborted: false });
      observe(24, [8, 32]);

      observe(buffered ? 10 : 6, [8, 32], PlaybackTickReason.Seeking);
      expect(extension.aborted).toBe(!buffered);
      expect(
        ctx.requests
          .filter((r) => !r.finished && !r.aborted)
          .map((r) => r.url.split("/").at(-1)),
      ).toEqual([buffered ? "first-video-8.ts" : "first-video-1.ts"]);
      expect(ctx.seeks).toEqual([]);
      expect(ctx.errors).toEqual([]);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each([false, true])(
  "checks gaps on a seeking observation after scheduling, refill %s",
  async (refill) => {
    const ctx = await createProbeHarness({
      mediaDuration: 40,
      mediaOffset: 0,
      singleTrack: true,
    });
    const hole = refill ? [0, 4, 12, 32] : [0, 4, 4.1, 32];
    const observe = (position, reason = PlaybackTickReason.Requested) =>
      observeBuffers(ctx, position, hole, undefined, hole, { reason });
    try {
      ctx.start();
      ctx.completeAppends();
      for (let index = 1; index < 8; index++) {
        ctx.finish(`first-video-${index}.ts`);
        ctx.completeAppends();
      }
      ctx.dispatcher.set_buffer_goal(4);
      observe(1);
      expect(ctx.seeks).toEqual([]);

      observe(refill ? 6 : 4, PlaybackTickReason.Seeking);
      if (refill) {
        // Seeking reconsiders the missing segment before recovery is evaluated.
        expect(
          ctx.requests.some(
            (request) =>
              !request.finished &&
              !request.aborted &&
              request.url.endsWith("first-video-1.ts"),
          ),
        ).toBe(true);
        expect(ctx.seeks).toEqual([]);
        ctx.finish("first-video-1.ts");
        ctx.completeAppends([0, 32]);
        observeBuffers(ctx, 6, [0, 32], undefined, [0, 32]);
        expect(ctx.seeks).toEqual([]);
      } else {
        // This small initial hole does not cause the selector to retry.
        expect(ctx.seeks).toEqual([4.1 + 0.01]);
      }
      expect(ctx.errors).toEqual([]);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each(
  [MediaType.Audio, MediaType.Video].flatMap((pendingType) =>
    [0, 100].flatMap((mediaOffset) =>
      [false, true].map((holeRemains) => ({
        pendingType,
        mediaOffset,
        holeRemains,
      })),
    ),
  ),
)(
  "waits for relevant appends: %j",
  async ({ pendingType, mediaOffset, holeRemains }) => {
    const ctx = await createProbeHarness({ mediaDuration: 40, mediaOffset });
    const mediaRanges = (bounds) => bounds.map((x) => x + mediaOffset);
    const hole = mediaRanges([0, 4, 12, 32]);
    const observe = (fresh) =>
      observeBuffers(ctx, mediaOffset + 3.9, hole, fresh, fresh);
    const complete = (id, buffer, bounds) => {
      expect(buffer.pending.length).toBeGreaterThan(0);
      buffer.pending.shift();
      ctx.dispatcher.on_source_buffer_update(
        id,
        new JsTimeRanges(new Float64Array(bounds)),
      );
    };
    try {
      ctx.start();
      ctx.completeAppends();
      for (let index = 1; index < 8; index++) {
        ctx.finish(`first-video-${index}.ts`);
        ctx.finish(`first-audio-${index}.ts`);
        for (const [id, buffer] of ctx.buffers) {
          if (buffer.mediaType !== pendingType)
            complete(id, buffer, mediaRanges([0, 32]));
        }
      }
      ctx.dispatcher.set_buffer_goal(4);
      expect(
        ctx.requests.filter((request) => !request.finished && !request.aborted),
      ).toEqual([]);

      // Two appends start before the next range; later appends must not block a jump.
      observe(hole);
      expect(ctx.seeks).toEqual([]);
      const [id, buffer] = [...ctx.buffers].find(
        ([, buffer]) => buffer.mediaType === pendingType,
      );
      const partial = holeRemains ? hole : mediaRanges([0, 8, 12, 32]);
      complete(id, buffer, partial);
      observe(partial);
      expect(ctx.seeks).toEqual([]);

      const fresh = holeRemains ? hole : mediaRanges([0, 32]);
      complete(id, buffer, fresh);
      expect(buffer.pending.length).toBeGreaterThan(0);
      // The media-element snapshot still contains the old hole after completion.
      observe(fresh);
      expect(ctx.seeks).toEqual(holeRemains ? [mediaOffset + 12.01] : []);
      expect(ctx.errors).toEqual([]);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);

it.each([
  { audio: [0, 32], video: [0, 32], jump: undefined },
  { audio: [0, 4, 8, 32], video: [0, 4, 12, 32], jump: 12.01 },
  { audio: undefined, video: [0, 4, 12, 32], jump: undefined },
  { audio: [0, 4, 8, 32], video: undefined, jump: undefined },
  { audio: [], video: [0, 4, 12, 32], jump: undefined },
  { audio: [0, 32], video: [], jump: undefined },
  { singleTrack: true, audio: undefined, video: [0, 4, 12, 32], jump: 12.01 },
])(
  "uses SourceBuffer ranges for gaps: %j",
  async ({ singleTrack = false, audio, video, jump }) => {
    const ctx = await createProbeHarness({
      mediaDuration: 40,
      mediaOffset: 0,
      singleTrack,
    });
    try {
      ctx.start();
      ctx.completeAppends();
      for (let index = 1; index < 8; index++) {
        ctx.finish(`first-video-${index}.ts`);
        if (!singleTrack) ctx.finish(`first-audio-${index}.ts`);
        ctx.completeAppends();
      }
      ctx.dispatcher.set_buffer_goal(4);
      observeBuffers(ctx, 3.9, [0, 4, 8, 32], audio, video);
      expect(ctx.seeks).toEqual(jump === undefined ? [] : [jump]);
      expect(ctx.errors).toEqual([]);
    } finally {
      ctx.dispatcher.stop();
      ctx.dispatcher.free();
    }
  },
);
