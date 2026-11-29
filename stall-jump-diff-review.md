# Review: jumping to a segment start inside a buffer hole

Review of an uncommitted diff to `src/rs-core/media_element/stall_resolver.rs`
and `src/rs-core/dispatcher/core/mod.rs`. Facts were checked in code unless
marked (not run). Re-check names before relying on this: code may have changed.
All times are playlist seconds.

## What the diff does

- `resolve` (stall resolver) merges audio and video expected media with
  `ExpectedMedia::earliest`.
- It computes a jump target over the hole:
  - the next buffered start, if loading adds nothing before it (as before);
  - otherwise `From(start)`, when `start` is after the hole's start: a position
    inside the hole.
- It doesn't jump if an append is pending before the target.
- It seeks to target + 0.01.
- In the dispatcher, the XXX TODO about a segment start inside a hole past the
  goal is replaced with a comment ("playback may jump to it, so loading can
  continue from there"), plus a TODO to measure the goal in buffered seconds
  like hls.js. The goal-0 XXX TODO becomes a plain TODO.

## Main problem: the dispatcher relies on the stall resolver's behavior

- The new dispatcher comment ("playback may jump to it, so loading can continue
  from there") justifies the dispatcher's choice not to load the segment by what
  the stall resolver will do.
- AGENTS.md: "Keep caller-specific assumptions in the caller; a callee should
  only rely on context made explicit in its inputs or contract."
- The dispatcher's contract with the resolver is `ExpectedMedia`: "loading may
  still add media from this position onward". It says nothing about the
  resolver seeking there. Whether loading resumes now depends on an undocumented
  resolver behavior. If the resolver changes, e.g. stops jumping into
  unbuffered positions, the permanent stall comes back silently.
- The resolver side has the mirror problem. Its new comment ("loading may only
  continue once playback gets closer to it, e.g. because of the buffer goal")
  justifies the jump with the dispatcher's buffer-goal logic, which the
  resolver doesn't own. Jumping to `From(start)` is itself within the contract
  (nothing is added before `start`); the stated reason is not.

## Fixed: a hole with data buffered after it

Setup:

- Buffered 0–12 and 28–40.
- 12–20 was supplied but its media never appeared; the loading history won't
  reload it.
- The next segment proposed starts at 20. Goal 8.
- Playback is stalled at 12.

Result:

- Expected media is `From(20)`, because 20 is not before 12 + 8.
- Before the diff: no load and no jump, so a permanent stall.
- With the diff:
  - the hole is 12–28 and loading adds nothing before 20, so the target is 20;
  - it seeks to 20.01;
  - `on_seek` then puts the goal end at 28.01, so the segment at 20 is needed
    and loads.
- A goal of 0 also works after the jump, because of the +0.01.

## Not fixed: nothing buffered after the hole

Setup: same as above, but nothing is buffered after 12.

- The jump only happens once a hole is found. `buffer_hole` comes from
  `find_next_gap(ranges, position)`.
- `find_next_gap` returns `None` when no buffered range starts after the
  position (the `?` on the search for the next range's start).
- `jump_target` is `buffer_hole.and_then(...)`, so there's no target and no
  jump.
- The segment at 20 is never loaded. Still a permanent stall.
- The new dispatcher comment is accurate as written, but this case behaves the
  same as before.

## New risk: a pending request while an eviction opens a hole

This makes the existing pending-request TODO worse: while a request is pending,
expected media is `From(pending.start)`, which hides media evicted before that
start.

Sequence:

1. 0–20 and 24–40 are buffered. A request for the segment at 20 is pending.
2. The browser evicts 4–20, leaving 0–4 and 24–40 buffered.
3. Expected media is `From(20)`, from the pending request.
4. The playhead reaches 4. The hole is 4–24 and nothing is expected before 20,
   so the diff jumps to 20.01.
5. 4–20 is skipped. It would have been reloaded after the request.

Why it would have been reloaded:

- The selector doesn't look at holes as such, but its loading history detects
  media that was seen buffered and then disappeared (`check_for_removed_data`,
  fed by observations).
- `most_needed_segment` then moves the cursor back to
  `first_position_to_reload`.
- The test `removed_data_can_be_retried_but_repeated_missing_data_cannot_loop`
  covers this: one reload is allowed.

Notes:

- `has_pending_append_before` doesn't block the jump, because the request isn't
  appended yet.
- Before the diff: no jump, since 20 is before the next buffered start 24.
- Rare: it needs eviction ahead of the playhead.

## Tentative: an extra request after the jump

- After a jump, `on_seek` restarts the selectors from target − 0.19 (the +0.01
  offset minus the selection margin).
- A restart reconsiders initial holes. So the segment ending at the target
  (16–20 in the fixed case) can be retried before the segment at the target.
  That's one extra request delaying the data playback is waiting for.
- Source: the restart rules and the test
  `restart_can_retry_an_absent_segment_until_its_playlist_end` (not run).
- The existing jump to the next buffered start has the same pattern.

## Other observations (not run)

- **Media starting slightly later than its playlist time.** The jump target is
  the segment's playlist start. If its media actually starts a bit later (e.g.
  20.05), the seek to 20.01 lands in a small hole. The existing jump logic
  resolves it once the segment is loaded.
- **Several jumps in a row.** If audio and video expect media from different
  starts inside the hole, `earliest` picks the lower one. The other type's hole
  can then cause a second jump later.
- **A gap at startup.** With the playhead at 0 and the first segment starting
  later (e.g. 10), `From(10)` is after the hole's start, so the new rule jumps
  it. This looks desirable.
- **Media skipped that could become fillable later.** The jump skips media the
  history won't reload now but could later, e.g. after a quality change, since
  the history is per playlist. That's consistent with what `From` means, but it
  is media skipped.
- **A 0.01 skip.** Seeking to target + 0.01 skips 0.01 of that segment's media.
  The existing jump to the next buffered start does the same.

## Checked, no problem found

- `reduce(ExpectedMedia::earliest)` gives the same answer as the old per-type
  `all(adds_nothing_before)`, for every combination of `Unknown`, `From` and
  `Nothing`.
- Replacement segments can't trigger the new jump. `find_replacement_segment`
  only looks inside the buffered stretch contiguous with the playhead, so a
  replacement's start is before the hole's start.
- A seek into unbuffered space doesn't jump on its own. The segment needed
  there starts at or before the position, or it's needed now and expected media
  is `Unknown`.

## Validation

- `cargo test --lib`: 233 pass.
- Not run in a browser. No test covers the new jump.
