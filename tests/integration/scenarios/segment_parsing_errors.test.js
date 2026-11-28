import { describe, expect, it } from "vitest";
import { waitForPlayerEvent } from "../../utils/player_test_tools.js";
import { getVodScenarioUrl } from "../../utils/vod_scenarios.js";
import setupPlayer from "../utils/player_setup";

const TEST_TIMEOUT_MS = 60_000;

/** Initialization segments with a box size smaller than its header. */
const INVALID_BOX_SIZES = ["size-7", "largesize-0", "largesize-8"];

/** Initialization segments with valid box sizes but no usable track info. */
const MISSING_TRACK_INFO = [
  "no-moov",
  "no-trak",
  "no-tkhd",
  "no-mdhd",
  "unknown-tkhd-version",
  "unknown-mdhd-version",
];

async function expectSegmentParsingError(ctx, scenarioId, expectedMessages) {
  const errorPromise = waitForPlayerEvent(ctx.player, "error");
  const stoppedPromise = waitForPlayerEvent(
    ctx.player,
    "playerStateChange",
    (state) => state === "Error",
  );

  ctx.player.load(getVodScenarioUrl(scenarioId));

  const [error] = await Promise.all([errorPromise, stoppedPromise]);
  expect(error.name).toBe("WaspSegmentParsingError");
  expect(error.code).toBe("SegmentParsingOtherError");
  for (const expectedMessage of expectedMessages) {
    expect(error.message).toContain(expectedMessage);
  }
  expect(ctx.player.getError()).toBe(error);
  expect(ctx.player.getPlayerState()).toBe("Error");
}

describe("Segment parsing errors", function () {
  const ctx = setupPlayer();

  it.each(INVALID_BOX_SIZES)(
    "fails when inspecting an init segment with an invalid box size (%s)",
    { timeout: TEST_TIMEOUT_MS },
    async (corruptionId) => {
      await expectSegmentParsingError(
        ctx,
        `fmp4-error-init-probe-${corruptionId}`,
        ["Segment inspection error", "ISOBMFF: Size out of range"],
      );
    },
  );

  it.each(INVALID_BOX_SIZES)(
    "fails when pushing an init segment with an invalid box size (%s)",
    { timeout: TEST_TIMEOUT_MS },
    async (corruptionId) => {
      await expectSegmentParsingError(
        ctx,
        `fmp4-error-init-push-${corruptionId}`,
        ["invalid initialization segment", "ISOBMFF: Size out of range"],
      );
    },
  );

  it.each(MISSING_TRACK_INFO)(
    "fails when pushing an init segment without usable track information (%s)",
    { timeout: TEST_TIMEOUT_MS },
    async (corruptionId) => {
      await expectSegmentParsingError(
        ctx,
        `fmp4-error-init-push-${corruptionId}`,
        ["invalid initialization segment", "no usable track information"],
      );
    },
  );
});
