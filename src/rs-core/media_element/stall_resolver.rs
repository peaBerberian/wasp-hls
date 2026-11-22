use super::{ExpectedMedia, MediaElementReference};
use crate::{
    bindings::{jsStartRebuffering, jsStopRebuffering},
    utils::{logger::*, time_ranges::find_next_gap},
};

/// Distance before a buffer hole at which playback may stop and jump, in seconds.
const GAP_JUMP_DISTANCE: f64 = 0.5;

/// Rebuffering state and recovery from holes in the browser's buffered ranges.
pub(super) struct StallResolver {
    is_rebuffering: bool,
    min_buffer_time: f64,
}

impl StallResolver {
    pub(super) fn new() -> Self {
        Self {
            is_rebuffering: false,
            min_buffer_time: 5.,
        }
    }

    pub(super) fn is_rebuffering(&self) -> bool {
        self.is_rebuffering
    }

    /// Keep the resume threshold within the amount the loader is asked to buffer.
    pub(super) fn update_buffering_settings(
        &mut self,
        target_duration: Option<f64>,
        buffer_goal: f64,
    ) {
        // TODO: account for low-latency playlists.
        let normal_threshold = target_duration
            .map(|duration| (duration - 1.).clamp(2., 8.))
            .unwrap_or(5.);
        self.min_buffer_time = normal_threshold.min(buffer_goal.max(0.));
        log_debug!("Stall: Updating min_buffer_time: {}", self.min_buffer_time);
    }

    pub(super) fn set_rebuffering(&mut self, value: bool) {
        if self.is_rebuffering != value {
            self.is_rebuffering = value;
            log_info!(
                "Stall: Rebuffering {}",
                if value { "started" } else { "ended" }
            );
            if value {
                jsStartRebuffering();
            } else {
                jsStopRebuffering();
            }
        }
    }
}

// TODO: Return playback actions (hold, resume or seek) and let the media element
// apply them.
pub(super) fn resolve(media: &mut MediaElementReference) {
    let Some(observation) = media.last_observation.as_ref() else {
        media.stall_resolver.set_rebuffering(true);
        return;
    };
    if media.is_seek_pending() {
        // Wait for an observation which accounts for the requested position.
        return;
    }

    let position = media.wanted_position();
    let common = media.common_buffered_ranges();
    // SourceBuffer ranges may be newer than the media element snapshot.
    // Use the same ranges for rebuffering and hole detection when available.
    // TODO: Consider requiring the media element snapshot to also show little
    // playable data before starting recovery. Newer worker ranges may reflect
    // eviction behind the actual playhead and cause a pause or backward seek.
    // Still allow newer ranges to justify resuming playback sooner.
    let buffer_ahead = match common.as_ref() {
        Some(ranges) => ranges
            .iter()
            .find(|&&(start, end)| start <= position && position < end)
            .map_or(0., |&(_, end)| end - position),
        None => observation
            .buffered()
            .buffer_gap(observation.current_time())
            .unwrap_or(0.),
    };
    let buffer_hole = common
        .as_ref()
        .and_then(|ranges| find_next_gap(ranges, position));
    let skip_target = buffer_hole.and_then(|(end, _)| {
        let states = media.hole_fill_states()?;
        find_hole_skip_target(&states, end)
    });
    // readyState may stay at 2 while the last buffered frames are playing.
    let can_play_to_end = observation.ended()
        || (observation.ready_state() >= 2 && media.buffers_ended() && buffer_hole.is_none())
        || (buffer_ahead > 0.
            && buffer_ahead >= observation.duration() - observation.current_time() - 0.001);
    let should_rebuffer = if can_play_to_end {
        false
    } else if skip_target.is_some() {
        // Play toward the hole even below the normal resume threshold.
        buffer_ahead <= GAP_JUMP_DISTANCE
    } else if media.stall_resolver.is_rebuffering {
        buffer_ahead <= 0. || buffer_ahead < media.stall_resolver.min_buffer_time
    } else {
        buffer_ahead < GAP_JUMP_DISTANCE
    };

    media.stall_resolver.set_rebuffering(should_rebuffer);
    if let (Some((end, _)), Some(target)) = (buffer_hole, skip_target) {
        if should_rebuffer && end - position <= GAP_JUMP_DISTANCE {
            let seek_target = target + 0.01;
            log_warn!(
                "Stall: Jumping over a browser buffer hole (p:{}, e:{}, t:{}, to:{})",
                position,
                end,
                target,
                seek_target,
            );
            media.seek(seek_target);
        }
    }
}

/// What a media buffer has and may still get, used to find what part of a hole stays empty.
pub(super) struct HoleFillState {
    /// Buffered ranges, in playlist seconds.
    pub(super) ranges: Vec<(f64, f64)>,
    /// What loading may still add.
    pub(super) expected: ExpectedMedia,
    /// Earliest position a pending append could fill, see `SourceBuffer::pending_append_start`.
    pub(super) pending_append_start: Option<f64>,
}

impl HoleFillState {
    /// End of the part from `position` that this buffer misses and will never get.
    /// Returns `position` if it has or may still get data there, infinity if it never will.
    fn empty_until(&self, position: f64) -> f64 {
        if self
            .ranges
            .iter()
            .any(|&(start, end)| start <= position && position < end)
        {
            return position;
        }
        let next_start = self
            .ranges
            .iter()
            .map(|&(start, _)| start)
            .find(|&start| start > position)
            .unwrap_or(f64::INFINITY);
        let expected = match self.pending_append_start {
            Some(start) => self.expected.earliest(ExpectedMedia::From(start)),
            None => self.expected,
        };
        match expected {
            ExpectedMedia::Unknown => position,
            ExpectedMedia::From(start) => next_start.min(start).max(position),
            ExpectedMedia::Nothing => next_start,
        }
    }
}

/// Position after the part of a hole, starting at `hole_start`, that will stay empty.
/// Each buffer only blocks playback where it misses data and will never get it. Returns `None`
/// when nothing can be skipped or when the empty part has no end.
fn find_hole_skip_target(states: &[HoleFillState], hole_start: f64) -> Option<f64> {
    let mut position = hole_start;
    loop {
        // Skipping one buffer's empty part may land in another buffer's empty part.
        let next = states
            .iter()
            .map(|state| state.empty_until(position))
            .fold(position, f64::max);
        if next.is_infinite() {
            return None;
        }
        if next <= position {
            return (position > hole_start).then_some(position);
        }
        position = next;
    }
}

#[cfg(test)]
mod tests {
    use super::{find_hole_skip_target, ExpectedMedia, HoleFillState};

    fn state(ranges: &[(f64, f64)], expected: ExpectedMedia) -> HoleFillState {
        HoleFillState {
            ranges: ranges.to_vec(),
            expected,
            pending_append_start: None,
        }
    }

    #[test]
    fn skips_the_whole_hole_when_nothing_fills_it() {
        let states = [
            state(&[(0., 10.), (12., 20.)], ExpectedMedia::Nothing),
            state(&[(0., 10.), (12., 20.)], ExpectedMedia::From(20.)),
        ];
        assert_eq!(find_hole_skip_target(&states, 10.), Some(12.));
    }

    #[test]
    fn ignores_buffers_with_data_in_the_hole() {
        // Video may still load before 12 but has no hole there.
        let states = [
            state(&[(0., 10.), (12., 20.)], ExpectedMedia::Nothing),
            state(&[(0., 20.)], ExpectedMedia::Unknown),
        ];
        assert_eq!(find_hole_skip_target(&states, 10.), Some(12.));
    }

    #[test]
    fn stops_where_another_buffer_will_be_filled() {
        let states = [
            state(&[(0., 10.), (14., 20.)], ExpectedMedia::Nothing),
            state(&[(0., 12.), (16., 20.)], ExpectedMedia::From(12.)),
        ];
        assert_eq!(find_hole_skip_target(&states, 10.), Some(14.));
    }

    #[test]
    fn follows_empty_parts_across_buffers() {
        let states = [
            state(&[(0., 10.), (13., 20.)], ExpectedMedia::Nothing),
            state(&[(0., 12.), (15., 20.)], ExpectedMedia::Nothing),
        ];
        assert_eq!(find_hole_skip_target(&states, 10.), Some(15.));
    }

    #[test]
    fn does_not_skip_what_may_be_filled() {
        let unknown = [
            state(&[(0., 10.), (12., 20.)], ExpectedMedia::Unknown),
            state(&[(0., 20.)], ExpectedMedia::Nothing),
        ];
        assert_eq!(find_hole_skip_target(&unknown, 10.), None);
        let mut pending = state(&[(0., 10.), (12., 20.)], ExpectedMedia::Nothing);
        pending.pending_append_start = Some(11.);
        assert_eq!(find_hole_skip_target(&[pending], 10.), Some(11.));
        let mut init = state(&[(0., 10.), (12., 20.)], ExpectedMedia::Nothing);
        init.pending_append_start = Some(f64::NEG_INFINITY);
        assert_eq!(find_hole_skip_target(&[init], 10.), None);
    }

    #[test]
    fn does_not_skip_to_an_unknown_end() {
        let states = [state(&[(0., 10.)], ExpectedMedia::Nothing)];
        assert_eq!(find_hole_skip_target(&states, 10.), None);
    }
}
