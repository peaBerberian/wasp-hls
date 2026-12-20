use crate::{
    bindings::MediaType,
    media_element::{BufferedChunk, SegmentQualityContext},
    parser::{
        InitSegmentInfo, MediaPlaylistPermanentId, MediaSegmentInfo, PlaylistSequenceInfo,
        SegmentList, SegmentTimeInfo,
    },
    utils::logger::*,
};

mod segment_loading_history;

use segment_loading_history::SegmentLoadingHistory;

/// Minimum distance from playback, in seconds, before replacing buffered media.
const MIN_FAST_QUALITY_SWITCH_LEAD_SECONDS: f64 = 3.;

/// Tolerated missing coverage, in playlist seconds.
const MISSING_DATA_TOLERANCE: f64 = 0.5;

/// Indicate the most prioritary segment to load according to the given situation.
///
/// Internally, the `NextSegmentSelectors` contains a `NextSegmentSelector` for each type of media,
/// each keeping a state keeping track of which segment has already been loaded (or as written
/// here, "validated"), which did not need to be loaded and other state helping it toward
/// communicating which segment it thinks should be loaded next.
pub(crate) struct NextSegmentSelectors {
    /// Segment-selection logic for the audio media type
    audio: NextSegmentSelector,
    /// Segment-selection logic for the video media type
    video: NextSegmentSelector,
}

impl NextSegmentSelectors {
    /// Create a new `NextSegmentSelectors`, which will start selecting segments from `base_pos`
    /// (as a playlist time in seconds).
    ///
    /// As the current playback position advances, it is then recommended to update the base
    /// position (here indicated by `base_pos`) regularly by calling the `advance_position`
    /// method on the returned instance.
    ///
    /// If the position completely changes due to a seek, or if the buffer is emptied due to an
    /// exceptional event, the `restart_from_position` method should be called instead to prevent
    /// the `NextSegmentSelector`s from just continuing to provide the following segments.
    pub(crate) fn new(base_pos: f64) -> Self {
        Self {
            audio: NextSegmentSelector::new(base_pos),
            video: NextSegmentSelector::new(base_pos),
        }
    }

    /// Re-sets to its initial state all underlying `NextSegmentSelector` instances, starting at the given "base position".
    ///
    /// Resetting the `NextSegmentSelector`s this way will lead them to lose much of their internal
    /// state they keep to know which segment should be loaded next. As such, this method should
    /// most likely only be called when stopping the current content or when switching to another
    /// content.
    pub(crate) fn reset_selectors(&mut self, pos: f64) {
        let pos = f64::max(0., pos);
        self.audio.reset(pos);
        self.video.reset(pos);
    }

    /// Updates the "base position" - used by the `NextSegmentSelectors` and its inner
    /// `NextSegmentSelector`s - after it advances due to regular content playback.
    ///
    /// The "base position" is the starting position, in playlist time in seconds, from which a
    /// `NextSegmentSelector` might want to look for segments. It is generally intended to be set to
    /// the current position.
    /// As such, the "base position" has to be updated regularly, to improve the
    /// `NextSegmentSelector`'s accuracy.
    ///
    /// /!\ This method should only be called when the position advances due to regular playback.
    /// In case of a seek, or to reset the `NextSegmentSelector` after the buffer has been emptied,
    /// `restart_from_position` should be called instead so the `NextSegmentSelector`s don't just
    /// continue to provide you with the next chronological segment as they do normally (with some
    /// exceptions).
    pub(crate) fn advance_position(&mut self, pos: f64) {
        self.audio.advance_position(pos);
        self.video.advance_position(pos);
    }

    /// Force the `NextSegmentSelectors` and its inner `NextSegmentSelector`s to re-consider
    /// segments from the new given "base position", generally due to a seek or to
    /// exceptional situations like after emptying the buffer.
    ///
    /// The "base position" is the starting position, in playlist time in seconds, from which a
    /// `NextSegmentSelector` might want to look for segments. It is generally intended to be set to
    /// the current position.
    ///
    /// This method is NOT intended to be called when playback regularly advances, in which case you
    /// should call `advance_position` instead.
    ///
    /// The big difference between the two is that `advance_position` allows the
    /// `NextSegmentSelector`s to still rely on their respectively last returned segments to
    /// generally return the consecutive ones.
    /// When seeking or flushing buffers, you generally don't want to pick-up from the last returned
    /// segment, as the position might have completely changed. You want to restart from scratch
    /// instead.
    /// Previously supplied segments with parts never seen buffered can also be proposed again.
    pub(crate) fn restart_from_position(&mut self, pos: f64) {
        let pos = f64::max(0., pos);
        self.audio.restart_from_position(pos);
        self.video.restart_from_position(pos);
    }

    /// If any type has a replacement, use the replacement variant for all types.
    pub(crate) fn select(
        &mut self,
        inputs: [SelectionInput<'_>; 2],
    ) -> [(MediaType, Option<MostNeededSegmentInfo>); 2] {
        let inspected = inputs.map(|input| {
            let replacement = input.replacement.map_or(Replacement::None, |candidate| {
                self.get(input.media_type)
                    .find_replacement_segment(&candidate, input.inventory)
            });
            (input, replacement)
        });
        let replacing = inspected
            .iter()
            .any(|(_, replacement)| matches!(replacement, Replacement::Segment(_)));
        inspected.map(|(input, replacement)| {
            let candidate = if replacing {
                input.replacement
            } else {
                input.addition
            };
            let selected = candidate.map(|candidate| {
                self.get_mut(input.media_type).most_needed_segment(
                    candidate,
                    replacement,
                    input.inventory,
                )
            });
            (input.media_type, selected)
        })
    }

    fn get(&self, media_type: MediaType) -> &NextSegmentSelector {
        match media_type {
            MediaType::Audio => &self.audio,
            MediaType::Video => &self.video,
        }
    }

    /// Get the unique `NextSegmentSelector` for the type of media communicated as a mutable
    /// reference.
    ///
    /// Obtaining the type-specific `NextSegmentSelector` then allows to obtain which segment have
    /// to be loaded next for that particular type.
    ///
    /// Because most of the `NextSegmentSelector`'s method might update its internal state, you
    /// generally want to obtain a mutable reference of it.
    pub(crate) fn get_mut(&mut self, media_type: MediaType) -> &mut NextSegmentSelector {
        match media_type {
            MediaType::Audio => &mut self.audio,
            MediaType::Video => &mut self.video,
        }
    }
}

pub(crate) struct NextSegmentSelector {
    /// Interface allowing to keep track of which audio and video segments we need to load next.
    // TODO: scan the wanted window on each selection instead of keeping a cursor?
    segment_cursor: SegmentCursor,

    /// History of accepted media.
    ///
    /// This allows to prevent segment-loading-loop for complex cases where the decoding-side is
    /// not reliable.
    ///
    /// Also decides when observed buffer loss warrants another loading attempt.
    validated_segments: SegmentLoadingHistory,

    /// Approximation of the current playback position, which will be used as a base position where
    /// segments should start to be loaded.
    base_pos: f64,

    /// Status in the `NextSegmentSelector` regarding the initialization segment.
    init_status: InitializationSegmentSelectorStatus,

    /// Playlist ID last considered with a usable playlist. A change invalidates initialization
    /// segment state and requires recomputing the chronological cursor from inventory.
    last_playlist_id: Option<MediaPlaylistPermanentId>,

    /// When `false`, previous state (e.g. `segment_cursor`) can be relied on to check for the
    /// segment to request.
    /// If `true`, we'll have to restart computing what the next position to request should be.
    needs_starting_position_recompute: bool,

    /// Information on segments that were voluntarily not returned by the `NextSegmentSelector`
    /// because "better" segments were already present in the buffer at its place.
    ///
    /// For example, let's say we're now loading 720p video segments. While iterating on the next
    /// chronological segment, we find out that a 1080p segment is already found for
    /// the same wanted positions. In such cases, that new 720p segment is skipped (it is not
    /// returned by the `NextSegmentSelector`) and its time information is added to this property.
    ///
    /// Because they were not part of the current `NextSegmentSelector` iteration, already buffered
    /// segments which led to the filling of that object may disappear from the buffer at any time,
    /// for example because a previous buffer cleaning operation to remove them was pending before
    /// and has now finished.
    /// To ensure that playback can still continue, segments that have been previously skipped
    /// should be re-checked regularly, if it is needed again, the segment should be loaded.
    skipped_segments: Vec<SegmentTimeInfo>,
}

impl NextSegmentSelector {
    /// Create a new `NextSegmentSelector`, which will start selecting segments from `base_pos` (as
    /// a playlist time in seconds) for a single type of media.
    ///
    /// As the current playback position advances, it is then recommended to update the base
    /// position (here indicated by `base_pos`) regularly by calling the `advance_position` method
    /// on the returned instance.
    ///
    /// If the position completely changes due to a seek, or if the buffer is emptied due to an
    /// exceptional event, the `restart_from_position` method should be called instead to prevent
    /// the `NextSegmentSelector`s from just continuing to provide the following segments.
    fn new(base_pos: f64) -> Self {
        let real_base_pos = f64::max(0., base_pos);
        Self {
            segment_cursor: SegmentCursor::new(base_pos),
            base_pos: real_base_pos,
            last_playlist_id: None,
            needs_starting_position_recompute: true,
            validated_segments: SegmentLoadingHistory::default(),
            init_status: InitializationSegmentSelectorStatus::Unchecked,
            skipped_segments: vec![],
        }
    }

    /// Reset the `NextSegmentSelector` state, as if no media segment nor init segment was
    /// returned by it, and start back from the given "base position".
    pub(crate) fn reset(&mut self, base_pos: f64) {
        self.base_pos = f64::max(0., base_pos);
        self.init_status = InitializationSegmentSelectorStatus::Unchecked;
        self.last_playlist_id = None;
        self.needs_starting_position_recompute = true;
        self.validated_segments = SegmentLoadingHistory::default();
        self.segment_cursor = SegmentCursor::new(base_pos);
        self.skipped_segments.clear();
    }

    /// See `NextSegmentSelectors`'s `advance_position` method.
    pub(crate) fn advance_position(&mut self, base_pos: f64) {
        self.base_pos = f64::max(0., base_pos);

        self.clean_skipped_segments();
    }

    /// See `NextSegmentSelectors`'s `restart_from_position` method.
    pub(crate) fn restart_from_position(&mut self, base_pos: f64) {
        self.base_pos = f64::max(0., base_pos);
        self.segment_cursor = SegmentCursor::new(base_pos);
        self.needs_starting_position_recompute = true;
        self.skipped_segments.clear();
        self.validated_segments.reconsider();
    }

    /// Check reported buffer ranges for removed data. Times are in playlist seconds.
    pub(crate) fn check_for_removed_data(&mut self, buffered: &[(f64, f64)]) {
        let reload_position = self.validated_segments.synchronize(buffered, self.base_pos);
        if let Some(position) = reload_position {
            self.segment_cursor
                .move_cursor(self.segment_cursor.current_cursor.min(position));
        }
    }

    /// Calling this method allows to indicate that the initialization segment identified by `id`
    /// was requested and as such, doesn't need to be returned anymore by this
    /// `NextSegmentSelector`.
    pub(crate) fn validate_init(&mut self, playlist_id: MediaPlaylistPermanentId, id: f64) {
        // Selection may have changed playlists while the request was pending.
        if self.last_playlist_id != Some(playlist_id) {
            self.invalidate_init();
            return;
        }
        if let InitializationSegmentSelectorStatus::Unvalidated(expected_id) = self.init_status {
            if expected_id != id {
                log_warn!(
                    "Validation of an initialization segment with unexpected id. Expected {expected_id}, got {id}."
                );
            }
        }
        self.init_status = InitializationSegmentSelectorStatus::Validated(id);
    }

    /// Clear the initialization validation.
    pub(crate) fn invalidate_init(&mut self) {
        self.init_status = InitializationSegmentSelectorStatus::Unchecked;
    }

    /// Register the corresponding segment as "validated" so it's not proposed again by the
    /// `NextSegmentSelector` (unless data was removed or selection restarted).
    pub(crate) fn validate_media(
        &mut self,
        playlist_id: MediaPlaylistPermanentId,
        sequence_info: PlaylistSequenceInfo,
        start: f64,
        end: f64,
    ) {
        self.validated_segments
            .insert(playlist_id, sequence_info, start, end);
    }

    /// Remove the segment's validation and move the cursor back to reconsider it.
    pub(crate) fn invalidate_media(
        &mut self,
        playlist_id: MediaPlaylistPermanentId,
        sequence_info: PlaylistSequenceInfo,
    ) {
        if let Some(start) = self.validated_segments.remove(playlist_id, sequence_info) {
            self.segment_cursor
                .move_cursor(self.segment_cursor.current_cursor.min(start));
        }
    }

    /// Returns the current most needed segment(s) according to the current situation and to the
    /// last "validated" init and media segment.
    ///
    /// The returned segment is the next one to load, however far it is from the base position.
    /// The caller decides whether it should be loaded now, e.g. by comparing its start to a buffer
    /// goal. Replacements are always proposed before additions placed after them.
    ///
    /// A replacement must come from the same playlist as `candidate`. A missing
    /// playlist can be fetched while extending the buffer from `candidate`.
    ///
    /// Once returned, the segment objects returned by this method have to be "validated" if they
    /// do have been requested, to avoid just getting the same segment on the next
    /// `most_needed_segment` call.
    /// To "validate" a segment, you can call `validate_init` if we're talking about an
    /// initialization segment, or `validate_media` if we're talking about a media segment.
    fn most_needed_segment(
        &mut self,
        candidate: SegmentSelectionCandidate<'_>,
        replacement: Replacement<'_>,
        inventory: &[BufferedChunk],
    ) -> MostNeededSegmentInfo {
        let context = &candidate.context;
        let selected_playlist_id = context.playlist_id();
        let playlist_to_refresh = match replacement {
            Replacement::NeedsPlaylist(id) => id,
            _ => selected_playlist_id,
        };
        let Some(segment_list) = candidate.playlist else {
            // The playlist doesn't seem to be fetched yet
            return MostNeededSegmentInfo {
                needed_segments: None,
                loading_complete: false,
                playlist_to_refresh,
            };
        };

        let replacement_segment = match replacement {
            Replacement::Segment(segment) => Some(segment),
            _ => None,
        };
        let previous_playlist_id = self.last_playlist_id;
        let has_quality_changed =
            previous_playlist_id.is_some() && previous_playlist_id != Some(selected_playlist_id);
        let should_recompute_starting_position = previous_playlist_id != Some(selected_playlist_id)
            || self.needs_starting_position_recompute;
        self.last_playlist_id = Some(selected_playlist_id);
        // A replacement moves the cursor inside the buffer. Recompute before returning to
        // additions, even when both purposes use the same playlist.
        self.needs_starting_position_recompute = replacement_segment.is_some();

        if should_recompute_starting_position {
            if has_quality_changed {
                log_debug!("Selector: Quality changed, recomputing starting position");
                self.init_status = InitializationSegmentSelectorStatus::Unchecked;
            } else if previous_playlist_id.is_none() {
                log_debug!("Selector: Initial media selection, computing starting position");
            } else {
                log_debug!("Selector: Recomputing starting position for the current media");
            }
            self.skipped_segments.clear();
            let start_pos = match replacement_segment {
                Some(segment) => segment.start(),
                None => self.find_contiguous_buffer_end(inventory),
            };
            self.segment_cursor.move_cursor(start_pos);
        }

        // Reconsider segments after eviction.
        if replacement_segment.is_none() {
            if let Some(position) = self
                .validated_segments
                .first_position_to_reload(self.base_pos)
            {
                self.segment_cursor
                    .move_cursor(self.segment_cursor.current_cursor.min(position));
            }
        }

        let most_needed_segment = if let Some(segment) = replacement_segment {
            segment
        } else {
            if let Some(val) = self.check_skipped_segments(context, inventory) {
                self.segment_cursor.move_cursor(val);
            }
            let Some(segment) =
                self.advance_to_next_segment_to_load(segment_list.media(), context, inventory)
            else {
                let loading_complete = candidate.is_ended
                    && !segment_list.media().is_empty()
                    && segment_list.media().iter().all(|segment| {
                        segment.duration() <= 0.
                            || segment.end() <= self.base_pos
                            || !self.validated_segments.needs_loading(
                                selected_playlist_id,
                                segment.sequence_info(),
                                self.base_pos,
                            )
                            || self.can_be_skipped(
                                segment.start(),
                                segment.end(),
                                context,
                                inventory,
                            )
                    });
                return MostNeededSegmentInfo {
                    needed_segments: None,
                    loading_complete,
                    playlist_to_refresh,
                };
            };
            segment
        };
        let known_gap_start = if replacement_segment.is_some() {
            None
        } else {
            self.known_gap_start(
                segment_list.media(),
                most_needed_segment,
                selected_playlist_id,
            )
        };
        let associated_init = segment_list.init_for(most_needed_segment);
        let init_segment = if let Some(i) = associated_init {
            match self.init_status {
                InitializationSegmentSelectorStatus::Validated(id) if id == i.id() => None,
                _ => {
                    self.init_status = InitializationSegmentSelectorStatus::Unvalidated(i.id());
                    Some(i)
                }
            }
        } else {
            self.init_status = InitializationSegmentSelectorStatus::NoneExists;
            None
        };
        MostNeededSegmentInfo {
            loading_complete: false,
            needed_segments: Some(NeededSegmentInfo {
                variant_id: candidate.variant_id,
                context: candidate.context,
                media_segment: Some((
                    most_needed_segment.clone(),
                    associated_init.map(|init| init.id()),
                )),
                init_segment: init_segment.cloned(),
                known_gap_start,
            }),
            playlist_to_refresh,
        }
    }

    /// Start of the known gap just before `segment`, in playlist seconds: a stretch where nothing
    /// will be loaded. That is playlist time with no segment, for example after `EXT-X-GAP`
    /// segments, and segments whose data is lost and won't be loaded again.
    ///
    /// Only looks back to the base position. `None` if there is no such stretch.
    fn known_gap_start(
        &self,
        media_segments: &[MediaSegmentInfo],
        segment: &MediaSegmentInfo,
        playlist_id: MediaPlaylistPermanentId,
    ) -> Option<f64> {
        let index = media_segments
            .iter()
            .position(|s| std::ptr::eq(s, segment))?;
        let mut gap_start = segment.start();
        for previous in media_segments[..index].iter().rev() {
            if previous.duration() <= 0. {
                continue;
            }
            // Playlist time with no segment is part of the gap.
            gap_start = gap_start.min(previous.end());
            if gap_start <= self.base_pos
                || !self.validated_segments.is_lost(
                    playlist_id,
                    previous.sequence_info(),
                    self.base_pos,
                )
            {
                break;
            }
            gap_start = previous.start();
        }
        (gap_start < segment.start()).then_some(gap_start)
    }

    /// Find the first segment that can replace lower-quality buffered media.
    fn find_replacement_segment<'a>(
        &self,
        candidate: &SegmentSelectionCandidate<'a>,
        inventory: &[BufferedChunk],
    ) -> Replacement<'a> {
        let playlist_id = candidate.context.playlist_id();
        let Some(first_index) = inventory
            .iter()
            .position(|chunk| chunk.playlist_end() > self.base_pos)
        else {
            return Replacement::None;
        };
        let mut previous_end = self.base_pos;
        for chunk in &inventory[first_index..] {
            if chunk.playlist_start() > previous_end + 0.001
                || chunk.is_dirty()
                || !chunk.covers_range(previous_end, chunk.playlist_end(), MISSING_DATA_TOLERANCE)
            {
                break;
            }

            let chunk_end = chunk.playlist_end();
            // TODO: Check the replacement segment's own start and duration as well. With
            // different segment boundaries, replacing this distant chunk may select a segment
            // which starts near the playhead and defeats the required lead below.
            let required_lead =
                MIN_FAST_QUALITY_SWITCH_LEAD_SECONDS.max(chunk_end - chunk.playlist_start());
            let can_replace = chunk.is_worse_than(&candidate.context)
                && previous_end - self.base_pos > required_lead;
            if can_replace {
                let Some(list) = candidate.playlist else {
                    return Replacement::NeedsPlaylist(playlist_id);
                };
                if let Some(segment) = list.media().iter().find(|seg| {
                    seg.duration() > 0.
                        && seg.end() > previous_end
                        && !self.was_segment_validated(playlist_id, seg)
                        && seg.start() < chunk_end
                }) {
                    return Replacement::Segment(segment);
                }
                // TODO: If this replaceable range lies beyond the cached live playlist's window,
                // ask to refresh the replacement playlist while continuing additions. Otherwise,
                // unchanged candidates can leave newer replacement opportunities undiscovered.
            }

            previous_end = chunk_end;
        }
        Replacement::None
    }

    fn was_segment_validated(
        &self,
        playlist_id: MediaPlaylistPermanentId,
        segment: &MediaSegmentInfo,
    ) -> bool {
        self.validated_segments
            .contains(playlist_id, segment.sequence_info())
    }

    /// Find the end of continuous buffered coverage from base_pos, regardless of quality.
    fn find_contiguous_buffer_end(&self, inventory: &[BufferedChunk]) -> f64 {
        let start = self.base_pos;
        let Some(mut curr_idx) = inventory
            .iter()
            .position(|segment| segment.playlist_end() > start)
        else {
            log_debug!("Selector: Starting position at base position: {}", start);
            return start;
        };
        let mut prev_end = start;
        while let Some(segment) = inventory.get(curr_idx) {
            if segment.playlist_start() > (prev_end + 0.001) || segment.is_dirty() {
                log_debug!(
                    "Selector: Segment non-contiguous or dirty starting from {}",
                    prev_end
                );
                return prev_end;
            }

            let buffered_start = segment.last_buffered_start();
            let buffered_end = segment.last_buffered_end();
            if buffered_start >= buffered_end || buffered_start - prev_end > MISSING_DATA_TOLERANCE
            {
                log_debug!("Selector: Eviction at {}", prev_end);
                return prev_end;
            }
            if segment.playlist_end() - buffered_end > MISSING_DATA_TOLERANCE {
                return prev_end.max(buffered_end);
            }
            prev_end = segment.playlist_end();
            curr_idx += 1;
        }
        log_debug!("Selector: Starting position after inventory: {}", prev_end);
        prev_end
    }

    /// Check that all elements in `self.skipped_segments` can still be skipped
    /// (there is non-garbage collected segments of better or equal quality to the given
    /// context in the current buffer).
    ///
    /// If not, remove segment from `self.skipped_segments` and return its starting position.
    fn check_skipped_segments(
        &mut self,
        context: &SegmentQualityContext,
        inventory: &[BufferedChunk],
    ) -> Option<f64> {
        for (seg_index, seg) in self.skipped_segments.iter().enumerate() {
            let seg_start = seg.start();
            if !self.can_be_skipped(seg_start, seg.end(), context, inventory) {
                log_debug!(
                    "Selector: Skipped segment can no longer be skipped (s:{})",
                    seg_start
                );
                // TODO: If several skipped segments lose coverage, the next call can
                // advance past this one before it has been validated.
                self.skipped_segments.remove(seg_index);
                return Some(seg_start);
            }
        }
        None
    }

    /// Returns the first segment from the cursor that needs loading.
    ///
    /// Segments before it are passed when already supplied, or when equal- or higher-quality
    /// media already covers them, through a project-specific optimization called "smart quality
    /// switching". Passed segments move the cursor, and the covered ones among them are
    /// remembered in `skipped_segments`.
    fn advance_to_next_segment_to_load<'a>(
        &mut self,
        media_segments: &'a [MediaSegmentInfo],
        context: &SegmentQualityContext,
        inventory: &[BufferedChunk],
    ) -> Option<&'a MediaSegmentInfo> {
        // Never select media ending before the base position, even if a late validation or
        // skipped segment moved the cursor back.
        self.segment_cursor
            .move_cursor(self.segment_cursor.current_cursor.max(self.base_pos));
        loop {
            let position = self.segment_cursor.current_cursor;
            let si = media_segments
                .iter()
                .find(|s| s.duration() > 0. && s.end() > position)?;
            let segment_end = si.end();

            // As an extra safeguard against repeated downloads, also check
            // SegmentLoadingHistory. Smart quality switching below relies on the inventory;
            // history remembers supplied segments even when the inventory no longer contains
            // them. Reload only if history detected removed data and allowed another attempt.
            let supplied = !self.validated_segments.needs_loading(
                context.playlist_id(),
                si.sequence_info(),
                self.base_pos,
            );
            let covered =
                !supplied && self.can_be_skipped(si.start(), segment_end, context, inventory);
            if !supplied && !covered {
                return Some(si);
            }
            if covered {
                log_debug!(
                    "Selector: Segment can be skipped (s:{}, d: {})",
                    si.start(),
                    si.duration()
                );
                let skipped = SegmentTimeInfo::new(si.start(), si.duration());
                match self
                    .skipped_segments
                    .iter()
                    .position(|sk| sk.start() > si.start())
                {
                    Some(pos) => self.skipped_segments.insert(pos, skipped),
                    None => self.skipped_segments.push(skipped),
                }
            }
            self.segment_cursor.move_cursor(segment_end);
        }
    }

    /// Returns true if either a segment or a range of segments can be skipped, by communicating
    /// its start and end, context about its quality, and the inventory of already buffered
    /// segment.
    /// If `true`, this generally means that the wanted segment or segment ranges is currently
    /// unneeded.
    ///
    /// This method applies the project-specific "smart quality switching" optimization: skip
    /// downloads when equal- or higher-quality media is already buffered for the requested range.
    fn can_be_skipped(
        &self,
        start: f64,
        end: f64,
        context: &SegmentQualityContext,
        inventory: &[BufferedChunk],
    ) -> bool {
        let first_seg_pos = inventory.iter().position(|s| s.playlist_end() > start);
        if let Some(mut curr_idx) = first_seg_pos {
            let mut prev_seg_end = start;
            while let Some(mut curr_seg) = inventory.get(curr_idx) {
                if curr_seg.is_dirty()
                    || !curr_seg.covers_range(
                        prev_seg_end.max(self.base_pos),
                        curr_seg.playlist_end().min(end),
                        MISSING_DATA_TOLERANCE,
                    )
                    || curr_seg.is_worse_than(context)
                    || curr_seg.playlist_start() > (prev_seg_end + 0.05)
                {
                    return false;
                }

                if curr_seg.playlist_end() >= end {
                    return true;
                }

                curr_idx += 1;
                if curr_idx >= inventory.len() {
                    return false;
                }

                prev_seg_end = curr_seg.playlist_end();
                curr_seg = inventory.get(curr_idx).unwrap();
                if curr_seg.playlist_start() >= end {
                    return true;
                }
            }
        }
        false
    }

    /// To call regularly as `self.base_pos` changes to clear the `self.skipped_segments` the
    /// elements behind that position, as they now become unneeded.
    fn clean_skipped_segments(&mut self) {
        // remove everything before first skipped segment still concerned by `base_pos`
        match self
            .skipped_segments
            .iter()
            .position(|r| r.end() > self.base_pos)
        {
            None => self.skipped_segments.clear(),
            Some(0) => {}
            Some(x) => {
                self.skipped_segments.drain(0..x);
            }
        }
    }
}

/// "Validation status" regarding the initialization segment.
///
/// This enumeration allows to keep track of if the initialization segment for the last asked media
/// was validated (or if it doesn't exist), or not, thus allowing the `NextSegmentSelector` to
/// indicate whether it should be loaded or not.
#[derive(Clone, Copy, Debug)]
enum InitializationSegmentSelectorStatus {
    /// We did not check for an initialization segment yet.
    Unchecked,
    /// No initialization segment exist for that media
    NoneExists,
    /// We checked an returned an initialization segment the last call which add as an `id`
    /// property the f64 attached to this enum variant.
    ///
    /// Note that this `id` only identifies initialization segments per-quality. This identifier
    /// can be repeated in other qualities.
    Unvalidated(f64),
    /// An initialization segment exists and was "validated" it is not necessary to return it
    /// anymore.
    /// The associated `f64` is the `id` of that initialization segment.
    ///
    /// Note that this `id` only identifies initialization segments per-quality. This identifier
    /// can be repeated in other qualities.
    Validated(f64),
}

/// One variant the selector may use, with its latest available media playlist.
#[derive(Clone, Copy)]
pub(crate) struct SegmentSelectionCandidate<'a> {
    pub(crate) variant_id: u32,
    pub(crate) context: SegmentQualityContext,
    /// Cached segments may be selected without waiting for a live playlist refresh. `None` means
    /// no playlist has been loaded; refresh timing remains the caller's responsibility.
    ///
    /// TODO: When integrating the dispatcher, recover from expired cached segment requests using
    /// the failed segment's own media playlist. Refresh it with the normal reload timing and
    /// reconsider selection on terminal 404/410 instead of stopping playable buffered content.
    pub(crate) playlist: Option<&'a SegmentList>,
    pub(crate) is_ended: bool,
}

pub(crate) struct SelectionInput<'a> {
    pub(crate) media_type: MediaType,
    pub(crate) addition: Option<SegmentSelectionCandidate<'a>>,
    pub(crate) replacement: Option<SegmentSelectionCandidate<'a>>,
    pub(crate) inventory: &'a [BufferedChunk],
}

#[derive(Clone, Copy)]
enum Replacement<'a> {
    None,
    NeedsPlaylist(MediaPlaylistPermanentId),
    Segment(&'a MediaSegmentInfo),
}

pub(crate) struct MostNeededSegmentInfo {
    /// Next segments to request, whether or not they are needed now.
    needed_segments: Option<NeededSegmentInfo>,
    /// All required media through the end of a finalized playlist has been supplied.
    loading_complete: bool,
    /// ID of the playlist that should be fetched or normally refreshed. It may differ from
    /// the playlist containing `needed_segments`.
    playlist_to_refresh: MediaPlaylistPermanentId,
}

impl MostNeededSegmentInfo {
    pub(crate) fn loading_complete(&self) -> bool {
        self.loading_complete
    }

    pub(crate) fn needed_segments(&self) -> Option<&NeededSegmentInfo> {
        self.needed_segments.as_ref()
    }

    pub(crate) fn playlist_to_refresh(&self) -> MediaPlaylistPermanentId {
        self.playlist_to_refresh
    }
}

/// Segment information for segments that may now be loaded as returned by the
/// `NextSegmentSelector`.
pub(crate) struct NeededSegmentInfo {
    pub(crate) context: SegmentQualityContext,
    // Variant linked to the segment(s) that should be loaded.
    variant_id: u32,
    /// The initialization segment that should now be needed, corresponding to the inner
    /// information.
    ///
    /// `None` either if there's no needed initialization segment or if we consider that the last
    /// validated one is still compatible.
    init_segment: Option<InitSegmentInfo>,
    /// The media segment to load and its associated initialization ID, even if already validated.
    ///
    /// `None` if no media segment is currently needed.
    media_segment: Option<(MediaSegmentInfo, Option<f64>)>,
    /// Start of the known gap just before the media segment, in playlist seconds: nothing will be
    /// loaded between it and the segment's start. `None` if there is no such gap.
    known_gap_start: Option<f64>,
}

impl NeededSegmentInfo {
    pub(crate) fn variant_id(&self) -> u32 {
        self.variant_id
    }

    /// Returns the media segment to load and its associated initialization ID, if needed.
    pub(crate) fn media_segment(&self) -> Option<(&MediaSegmentInfo, Option<f64>)> {
        self.media_segment.as_ref().map(|(media, id)| (media, *id))
    }

    /// Returns the initialization segment that should be loaded.
    ///
    /// `None` if no initialization segment exists or the last validated one is still compatible.
    pub(crate) fn init_segment(&self) -> Option<&InitSegmentInfo> {
        self.init_segment.as_ref()
    }

    /// Start of the known gap just before the media segment, in playlist seconds: nothing will be
    /// loaded between it and the segment's start. `None` if there is no such gap.
    pub(crate) fn known_gap_start(&self) -> Option<f64> {
        self.known_gap_start
    }
}

/// Inner `NextSegmentSelector` mechanism allowing to keep track of until which segment we have
/// validation for now.
///
/// This allows to return the next consecutive segment, which is something you generally want to do
/// under regular playback.
///
/// An alternative would be having to re-determine the next segment each time based on buffer
/// inspection which would also have its own risks due to browsers being not perfect.
#[derive(Clone, Debug)]
pub(crate) struct SegmentCursor {
    /// The `SegmentCursor` will return as next segment the segment ending after this position.
    ///
    /// Can be set to the initially wanted position initially.
    /// Then, can be updated to the end playlist time of the last returned `MediaSegmentInfo`'s.
    current_cursor: f64,
}

impl SegmentCursor {
    /// Create a new `SegmentCursor` which will start from the first segment ending after
    /// `initial_pos`.
    pub(crate) fn new(initial_pos: f64) -> Self {
        Self {
            current_cursor: initial_pos,
        }
    }

    /// move_cursor the cursor at `pos`, so its next segment is the one ending after it.
    pub(crate) fn move_cursor(&mut self, pos: f64) {
        self.current_cursor = pos;
    }

    /// Get the first chronological segment in `media_segments` that ends after the cursor's
    /// position, unless it also starts at or after the given `maximum_position`.
    ///
    /// Returns `None` if no segment in `media_segments` respect those conditions.
    /// TODO: Remove
    fn get_next<'a>(
        &mut self,
        media_segments: &'a [MediaSegmentInfo],
        maximum_position: f64,
    ) -> Option<&'a MediaSegmentInfo> {
        let position = self.current_cursor;
        let next_seg = media_segments
            .iter()
            .find(|s| s.duration() > 0. && (s.end()) > position);
        match next_seg {
            Some(seg) if seg.start() <= maximum_position => next_seg,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MostNeededSegmentInfo, NextSegmentSelector, NextSegmentSelectors, Replacement,
        SegmentCursor, SegmentSelectionCandidate,
    };
    use crate::{
        bindings::MediaType,
        media_element::{BufferedChunk, SegmentQualityContext},
        parser::{MediaPlaylistPermanentId, MediaSegmentInfo, SegmentList, TopLevelPlaylist},
        utils::url::Url,
    };

    impl NextSegmentSelector {
        /// Apply the rule of `NextSegmentSelectors::select` when only this type is selected:
        /// use `replacement` only if it can replace buffered media.
        fn select_single_type(
            &mut self,
            addition: SegmentSelectionCandidate<'_>,
            replacement: SegmentSelectionCandidate<'_>,
            inventory: &[BufferedChunk],
        ) -> MostNeededSegmentInfo {
            let found = self.find_replacement_segment(&replacement, inventory);
            let candidate = if matches!(found, Replacement::Segment(_)) {
                replacement
            } else {
                addition
            };
            self.most_needed_segment(candidate, found, inventory)
        }
    }

    fn test_playlist_id(id: u32) -> MediaPlaylistPermanentId {
        MediaPlaylistPermanentId::new_for_test(id)
    }

    fn candidate<'a>(
        list: &'a SegmentList,
        context: &SegmentQualityContext,
    ) -> SegmentSelectionCandidate<'a> {
        SegmentSelectionCandidate {
            variant_id: context.playlist_id().as_u32(),
            context: *context,
            playlist: Some(list),
            is_ended: false,
        }
    }

    fn validate(
        selector: &mut NextSegmentSelector,
        segment: &MediaSegmentInfo,
        context: &SegmentQualityContext,
    ) {
        selector.validate_media(
            context.playlist_id(),
            segment.sequence_info(),
            segment.start(),
            segment.end(),
        );
    }

    fn playlist_starting_at(start_second: u32, segment_count: u32) -> TopLevelPlaylist {
        let mut text = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:{start_second:02}Z\n"
        );
        for number in 0..segment_count {
            text.push_str(&format!("#EXTINF:4,\nseg-{number}.m4s\n"));
        }
        TopLevelPlaylist::parse(
            text.as_bytes(),
            Url::new("https://example.com/media.m3u8".to_owned()),
        )
        .unwrap()
    }

    fn next_start(
        selector: &mut NextSegmentSelector,
        list: &SegmentList,
        context: &SegmentQualityContext,
        inventory: &[BufferedChunk],
    ) -> Option<f64> {
        selector
            .select_single_type(
                candidate(list, context),
                candidate(list, context),
                inventory,
            )
            .needed_segments
            .map(|needed| needed.media_segment.unwrap().0.start())
    }

    #[test]
    fn cancelled_appends_are_retried_after_cleanup_without_forgetting_other_attempts() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 5) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        for segment in &list.media()[..4] {
            validate(&mut selector, segment, &context);
        }
        selector.check_for_removed_data(&[(0., 8.), (10., 12.)]);
        // 8-12s failed, and the queued 12-16s append was cancelled. The
        // inventory keeps the failed append as dirty; old data remains at 10-12s.
        let mut inventory: Vec<_> = list.media()[..3]
            .iter()
            .map(|segment| BufferedChunk::new_for_test(segment.start(), segment.end(), context))
            .collect();
        inventory[2].mark_dirty();
        assert!(!selector.can_be_skipped(8., 12., &context, &inventory));
        for segment in &list.media()[2..4] {
            selector.invalidate_media(context.playlist_id(), segment.sequence_info());
        }
        selector.restart_from_position(0.);
        selector.check_for_removed_data(&[(0., 8.), (10., 12.)]);
        for segment in &list.media()[2..4] {
            assert_eq!(
                next_start(&mut selector, list, &context, &inventory),
                Some(segment.start())
            );
            validate(&mut selector, segment, &context);
            if segment.start() == 8. {
                inventory[2] = BufferedChunk::new_for_test(8., 12., context);
            }
        }
        // A successful retry with the same partial result must not loop.
        selector.check_for_removed_data(&[(0., 8.), (10., 16.)]);
        selector.restart_from_position(0.);
        assert_eq!(
            next_start(&mut selector, list, &context, &inventory),
            Some(16.)
        );
    }

    #[test]
    fn history_survives_playback_and_seeks_to_recover_prefix_and_tail_loss() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 5) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        for lost_tail in [false, true] {
            let mut inventory: Vec<_> = list.media()[..4]
                .iter()
                .map(|segment| BufferedChunk::new_for_test(segment.start(), segment.end(), context))
                .collect();
            let mut selector = NextSegmentSelector::new(0.);
            for segment in &list.media()[..4] {
                validate(&mut selector, segment, &context);
            }
            selector.check_for_removed_data(&[(0., 16.)]);
            selector.advance_position(17.);
            selector.restart_from_position(1.);
            assert_eq!(
                next_start(&mut selector, list, &context, &inventory),
                Some(16.)
            );
            validate(&mut selector, &list.media()[4], &context);
            selector.check_for_removed_data(&[(0., 20.)]);
            let retry_index = if lost_tail {
                inventory.truncate(2);
                selector.check_for_removed_data(&[(0., 8.), (16., 20.)]);
                2
            } else {
                inventory[1] = BufferedChunk::new_for_test(6., 8., context);
                selector.check_for_removed_data(&[(0., 4.), (6., 20.)]);
                1
            };
            let retry = &list.media()[retry_index];
            assert_eq!(
                next_start(&mut selector, list, &context, &inventory),
                Some(retry.start())
            );
            validate(&mut selector, retry, &context);
            assert_ne!(
                next_start(&mut selector, list, &context, &inventory),
                Some(retry.start())
            );
        }
    }

    #[test]
    fn a_backward_seek_retries_lost_coverage_without_another_observation() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 3) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        for segment in list.media() {
            validate(&mut selector, segment, &context);
        }
        selector.check_for_removed_data(&[(0., 12.)]);
        selector.advance_position(10.);
        selector.check_for_removed_data(&[(2., 12.)]);

        selector.restart_from_position(0.5);
        let inventory = [
            BufferedChunk::new_for_test(2., 4., context),
            BufferedChunk::new_for_test(4., 8., context),
            BufferedChunk::new_for_test(8., 12., context),
        ];
        assert_eq!(
            next_start(&mut selector, list, &context, &inventory),
            Some(0.)
        );
    }

    #[test]
    fn validation_advances_selection_without_observations_or_inventory() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 3) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        for segment in list.media() {
            // Selection alone must not consume the proposed segment.
            for _ in 0..2 {
                assert_eq!(
                    next_start(&mut selector, list, &context, &[]),
                    Some(segment.start())
                );
            }
            validate(&mut selector, segment, &context);
        }
        assert_eq!(next_start(&mut selector, list, &context, &[]), None);
    }

    #[test]
    fn a_later_download_does_not_overwrite_recovery_after_complete_removal() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 5) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        let mut inventory: Vec<_> = list.media()[..4]
            .iter()
            .map(|segment| BufferedChunk::new_for_test(segment.start(), segment.end(), context))
            .collect();
        for segment in &list.media()[..4] {
            validate(&mut selector, segment, &context);
        }
        selector.check_for_removed_data(&[(0., 16.)]);
        assert_eq!(
            next_start(&mut selector, list, &context, &inventory),
            Some(16.)
        );

        // The tail disappears while the 16-20s segment is being downloaded.
        inventory.truncate(2);
        selector.check_for_removed_data(&[(0., 8.)]);
        validate(&mut selector, &list.media()[4], &context);
        inventory.push(BufferedChunk::new_for_test(16., 20., context));
        for index in [2, 3] {
            let segment = &list.media()[index];
            assert_eq!(
                next_start(&mut selector, list, &context, &inventory),
                Some(segment.start())
            );
            validate(&mut selector, segment, &context);
        }
        assert_eq!(next_start(&mut selector, list, &context, &inventory), None);
    }

    #[test]
    fn skipped_segments_are_rechecked_when_quality_changes_without_buffer_loss() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 3) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(2., test_playlist_id(2));
        let higher = SegmentQualityContext::new(3., test_playlist_id(3));
        let lower = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        let mut inventory = [BufferedChunk::new_for_test(4., 8., higher)];
        assert_eq!(
            next_start(&mut selector, list, &context, &inventory),
            Some(0.)
        );
        validate(&mut selector, &list.media()[0], &context);
        assert_eq!(
            next_start(&mut selector, list, &context, &inventory),
            Some(8.)
        );
        selector.check_for_removed_data(&[(0., 8.)]);

        inventory[0] = BufferedChunk::new_for_test(4., 8., lower);
        selector.check_for_removed_data(&[(0., 8.)]);
        assert_eq!(
            next_start(&mut selector, list, &context, &inventory),
            Some(4.)
        );
    }

    #[test]
    fn the_next_segment_is_proposed_however_far_it_is() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 5) else {
            panic!("expected media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        for segment in &list.media()[..3] {
            validate(&mut selector, segment, &context);
        }

        let next =
            selector.select_single_type(candidate(list, &context), candidate(list, &context), &[]);
        assert!(!next.loading_complete());
        assert_eq!(
            next.needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            12.
        );

        // No known segment is left at the end of a live playlist.
        for segment in &list.media()[3..] {
            validate(&mut selector, segment, &context);
        }
        let live_end =
            selector.select_single_type(candidate(list, &context), candidate(list, &context), &[]);
        assert!(live_end.needed_segments().is_none());
        assert!(!live_end.loading_complete());

        // Nothing more is added once a finished playlist is fully loaded.
        let ended = SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        let complete = selector.select_single_type(ended, ended, &[]);
        assert!(complete.loading_complete());
    }

    #[test]
    fn completion_distinguishes_endlist_and_missing_media() {
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n0.m4s\n#EXTINF:4,\n1.m4s\n#EXT-X-ENDLIST\n",
            Url::new("https://example.com/video.m3u8".into()),
        ).unwrap() else { panic!("expected media playlist"); };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let ended = || SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        let mut selector = NextSegmentSelector::new(0.);
        let mut inventory = vec![BufferedChunk::new_for_test(0., 4., context)];
        validate(&mut selector, &list.media()[0], &context);

        let last = selector.select_single_type(ended(), ended(), &inventory);
        assert!(!last.loading_complete());
        assert_eq!(
            last.needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            4.
        );
        validate(&mut selector, &list.media()[1], &context);
        inventory.push(BufferedChunk::new_for_test(4., 8., context));
        selector.check_for_removed_data(&[(0., 8.)]);
        assert!(selector
            .select_single_type(ended(), ended(), &inventory)
            .loading_complete());

        // A live playlist may still grow even when all its current media is present.
        assert!(!selector
            .select_single_type(
                candidate(list, &context),
                candidate(list, &context),
                &inventory
            )
            .loading_complete());
        let missing = || SegmentSelectionCandidate {
            playlist: None,
            is_ended: true,
            ..candidate(list, &context)
        };
        assert!(!selector
            .select_single_type(missing(), missing(), &inventory)
            .loading_complete());

        inventory.pop();
        selector.check_for_removed_data(&[(0., 4.)]);
        let evicted = selector.select_single_type(ended(), ended(), &inventory);
        assert!(!evicted.loading_complete());
        assert_eq!(
            evicted
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            4.
        );
    }

    #[test]
    fn completion_ignores_time_before_the_playlist_start() {
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:2024-01-02T03:04:05Z\n#EXTINF:4,\n0.m4s\n#EXTINF:4,\n1.m4s\n#EXT-X-ENDLIST\n",
            Url::new("https://example.com/video.m3u8".into()),
        ).unwrap() else { panic!("expected media playlist"); };
        let list = playlist.playlist().segment_list();
        assert_eq!(list.media()[0].start(), 1_704_164_645.);
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let ended = || SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        let inventory: Vec<_> = list
            .media()
            .iter()
            .map(|segment| BufferedChunk::new_for_test(segment.start(), segment.end(), context))
            .collect();
        let playlist_start = list.media()[0].start();
        for base_pos in [0., playlist_start - 0.2, playlist_start] {
            let mut selector = NextSegmentSelector::new(base_pos);
            if base_pos < playlist_start {
                assert_eq!(selector.find_contiguous_buffer_end(&inventory), base_pos);
            }
            assert!(selector
                .select_single_type(ended(), ended(), &inventory)
                .loading_complete());
        }
    }

    #[test]
    fn completion_survives_supplying_earlier_media_after_the_final_segment() {
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n0.m4s\n#EXTINF:4,\n1.m4s\n#EXT-X-ENDLIST\n",
            Url::new("https://example.com/video.m3u8".into()),
        ).unwrap() else { panic!("expected media playlist"); };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let ended = || SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        let mut selector = NextSegmentSelector::new(4.);
        let mut inventory = vec![BufferedChunk::new_for_test(4., 8., context)];
        validate(&mut selector, &list.media()[1], &context);
        assert!(selector
            .select_single_type(ended(), ended(), &inventory)
            .loading_complete());

        selector.restart_from_position(0.);
        let earlier = selector.select_single_type(ended(), ended(), &inventory);
        assert!(!earlier.loading_complete());
        assert_eq!(
            earlier
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            0.
        );
        validate(&mut selector, &list.media()[0], &context);
        inventory.insert(0, BufferedChunk::new_for_test(0., 4., context));
        assert!(selector
            .select_single_type(ended(), ended(), &inventory)
            .loading_complete());
    }

    #[test]
    fn gc_recovery_revisits_earlier_media_before_reaching_the_playlist_end() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 10) else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        let mut inventory = vec![];
        for segment in &list.media()[..3] {
            validate(&mut selector, segment, &context);
            inventory.push(BufferedChunk::new_for_test(
                segment.start(),
                segment.end(),
                context,
            ));
        }
        selector.select_single_type(
            candidate(list, &context),
            candidate(list, &context),
            &inventory,
        );
        selector.check_for_removed_data(&[(0., 12.)]);
        inventory.remove(1);
        selector.check_for_removed_data(&[(0., 4.), (8., 12.)]);
        let selected = selector.select_single_type(
            candidate(list, &context),
            candidate(list, &context),
            &inventory,
        );
        assert_eq!(
            selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            4.
        );
        validate(&mut selector, &list.media()[1], &context);
        let selected = selector.select_single_type(
            candidate(list, &context),
            candidate(list, &context),
            &inventory,
        );
        assert_eq!(
            selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            12.
        );
    }

    #[test]
    fn a_gap_in_the_playlist_does_not_prevent_completion() {
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:00Z\n#EXTINF:4,\n0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:08Z\n#EXTINF:4,\n1.m4s\n#EXT-X-ENDLIST\n",
            Url::new("https://example.com/video.m3u8".into()),
        ).unwrap() else { panic!("expected media playlist"); };
        let list = playlist.playlist().segment_list();
        assert_eq!(list.media()[1].start(), 8.);
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let inventory = vec![
            BufferedChunk::new_for_test(0., 4., context),
            BufferedChunk::new_for_test(8., 12., context),
        ];
        let ended = || SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        let mut selector = NextSegmentSelector::new(0.);
        let selected = selector.select_single_type(ended(), ended(), &inventory);
        assert!(selected.needed_segments().is_none());
        assert!(selected.loading_complete());
    }

    #[test]
    fn buffer_loss_and_retry_do_not_require_inventory_entries() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 3) else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let ended = || SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        let mut selector = NextSegmentSelector::new(0.);
        for segment in list.media() {
            validate(&mut selector, segment, &context);
        }
        // The inventory lost its entries before append completion. History must
        // still stop duplicate loads, then notice data appearing and disappearing.
        selector.check_for_removed_data(&[]);
        let selected = selector.select_single_type(ended(), ended(), &[]);
        assert!(selected.loading_complete());
        assert!(selected.needed_segments().is_none());
        selector.check_for_removed_data(&[(0., 12.)]);
        selector.check_for_removed_data(&[(0., 4.), (8., 12.)]);
        let selected = selector.select_single_type(ended(), ended(), &[]);
        assert!(!selected.loading_complete());
        assert_eq!(
            selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            4.
        );
        validate(&mut selector, &list.media()[1], &context);
        // The retry does not restore the missing data: do not request it in a loop.
        for _ in 0..3 {
            selector.check_for_removed_data(&[(0., 4.), (8., 12.)]);
            let selected = selector.select_single_type(ended(), ended(), &[]);
            assert!(selected.loading_complete());
            assert!(selected.needed_segments().is_none());
        }
        // If data really returns, a separate later removal can be recovered again.
        selector.check_for_removed_data(&[(0., 12.)]);
        selector.check_for_removed_data(&[(0., 4.), (8., 12.)]);
        let selected = selector.select_single_type(ended(), ended(), &[]);
        assert!(!selected.loading_complete());
        assert_eq!(
            selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            4.
        );
    }

    #[test]
    fn accepted_media_without_inventory_can_complete_without_reloading() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(10, 2) else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(9.8);
        let ended = || SegmentSelectionCandidate {
            is_ended: true,
            ..candidate(list, &context)
        };
        for segment in list.media() {
            validate(&mut selector, segment, &context);
        }
        for _ in 0..3 {
            let selected = selector.select_single_type(ended(), ended(), &[]);
            assert!(selected.needed_segments().is_none());
            assert!(selected.loading_complete());
        }
        // A restart can retry supplied media that was never seen buffered.
        selector.restart_from_position(10.);
        for segment in list.media() {
            let selected = selector.select_single_type(ended(), ended(), &[]);
            assert_eq!(
                selected
                    .needed_segments()
                    .unwrap()
                    .media_segment()
                    .unwrap()
                    .0
                    .start(),
                segment.start()
            );
            assert!(!selected.loading_complete());
            validate(&mut selector, segment, &context);
        }
        let selected = selector.select_single_type(ended(), ended(), &[]);
        assert!(selected.needed_segments().is_none());
        assert!(selected.loading_complete());
        selector.reset(10.);
        let selected = selector.select_single_type(ended(), ended(), &[]);
        assert_eq!(
            selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            10.
        );
        assert!(!selected.loading_complete());
    }

    #[test]
    fn forward_selection_keeps_up_with_playback_without_validation() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 10) else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);

        for (position, expected_start) in [(0., 0.), (3.8, 0.), (4., 4.), (12.1, 12.), (12.1, 12.)]
        {
            selector.advance_position(position);
            let selected = selector.select_single_type(
                candidate(list, &context),
                candidate(list, &context),
                &[],
            );
            assert_eq!(
                selected
                    .needed_segments()
                    .unwrap()
                    .media_segment()
                    .unwrap()
                    .0
                    .start(),
                expected_start
            );
        }
    }

    #[test]
    fn forward_selection_preserves_progress_and_handles_late_validation() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 10) else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let context = SegmentQualityContext::new(1., test_playlist_id(1));
        let mut selector = NextSegmentSelector::new(0.);
        // Establish the playlist before validating media, as during playback.
        selector.select_single_type(candidate(list, &context), candidate(list, &context), &[]);
        for (validated_index, expected_start) in [(5, 8.), (0, 8.)] {
            selector.advance_position(10.);
            validate(&mut selector, &list.media()[validated_index], &context);
            let selected = selector.select_single_type(
                candidate(list, &context),
                candidate(list, &context),
                &[],
            );
            assert_eq!(
                selected
                    .needed_segments()
                    .unwrap()
                    .media_segment()
                    .unwrap()
                    .0
                    .start(),
                expected_start
            );
        }
        // Nothing from the late validation was observed: a restart can retry it.
        selector.restart_from_position(0.);
        let selected =
            selector.select_single_type(candidate(list, &context), candidate(list, &context), &[]);
        assert_eq!(
            selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            0.
        );
    }

    #[test]
    fn live_refresh_reconsiders_previously_unavailable_replacements() {
        let TopLevelPlaylist::DirectMedia(initial) = playlist_starting_at(0, 2) else {
            panic!("expected direct media playlist");
        };
        let TopLevelPlaylist::DirectMedia(updated) = playlist_starting_at(0, 10) else {
            panic!("expected direct media playlist");
        };
        let best_list = updated.playlist().segment_list();
        let safe_list = initial.playlist().segment_list();
        let addition_candidate = SegmentQualityContext::new(3., test_playlist_id(3));
        let replacement_candidate = SegmentQualityContext::new(2., test_playlist_id(2));
        let inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(
                    number as f64 * 4.,
                    (number + 1) as f64 * 4.,
                    SegmentQualityContext::new(1., test_playlist_id(1)),
                )
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);

        let first = selector.select_single_type(
            candidate(best_list, &addition_candidate),
            candidate(safe_list, &replacement_candidate),
            &inventory,
        );
        let first = first.needed_segments().unwrap();
        assert_eq!(
            first.variant_id(),
            addition_candidate.playlist_id().as_u32()
        );
        validate(
            &mut selector,
            first.media_segment().unwrap().0,
            &addition_candidate,
        );

        let refreshed = selector.select_single_type(
            candidate(best_list, &addition_candidate),
            candidate(best_list, &replacement_candidate),
            &inventory,
        );
        assert_eq!(refreshed.playlist_to_refresh(), test_playlist_id(2));
        assert_eq!(
            refreshed
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            8.
        );
    }

    #[test]
    fn accepted_replacements_survive_missing_buffer_and_candidate_changes() {
        let TopLevelPlaylist::DirectMedia(playlist) = playlist_starting_at(0, 10) else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let addition_candidate = SegmentQualityContext::new(3., test_playlist_id(3));
        let replacement_candidate = SegmentQualityContext::new(2., test_playlist_id(2));
        // Keep lower-quality inventory unchanged, as if every replacement failed to buffer.
        let inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(
                    number as f64 * 4.,
                    (number + 1) as f64 * 4.,
                    SegmentQualityContext::new(1., test_playlist_id(1)),
                )
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);
        // Validate a later segment first: this must not suppress earlier untried segments.
        validate(&mut selector, &list.media()[4], &replacement_candidate);
        for expected_start in [8., 12., 20.] {
            let selected = selector.select_single_type(
                candidate(list, &addition_candidate),
                candidate(list, &replacement_candidate),
                &inventory,
            );
            let segment = selected
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0;
            assert_eq!(segment.start(), expected_start);
            validate(&mut selector, segment, &replacement_candidate);
        }

        let changed_best = SegmentQualityContext::new(4., test_playlist_id(4));
        let stale = selector.select_single_type(
            candidate(list, &changed_best),
            SegmentSelectionCandidate {
                variant_id: 20,
                context: SegmentQualityContext::new(2.5, replacement_candidate.playlist_id()),
                playlist: Some(list),
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(stale.playlist_to_refresh(), test_playlist_id(4));

        // The lower-quality data still covers all replacement attempts.
        selector.check_for_removed_data(&[(0., 24.)]);
        selector.restart_from_position(0.);
        let retry = selector.select_single_type(
            candidate(list, &addition_candidate),
            candidate(list, &replacement_candidate),
            &inventory,
        );
        assert_eq!(
            retry
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            24.
        );
    }

    #[test]
    fn additions_resume_after_buffer_when_replacements_stop_on_the_same_playlist() {
        let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:4\n");
        for number in 0..10 {
            text.push_str(&format!("#EXTINF:4,\nseg-{number}.m4s\n"));
        }
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            text.as_bytes(),
            Url::new("https://example.com/media.m3u8".into()),
        )
        .unwrap() else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let low = SegmentQualityContext::new(1., test_playlist_id(1));
        let high = SegmentQualityContext::new(2., test_playlist_id(2));
        let inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(number as f64 * 4., (number + 1) as f64 * 4., low)
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);
        let replacement = selector
            .select_single_type(candidate(list, &high), candidate(list, &high), &inventory)
            .needed_segments
            .unwrap()
            .media_segment
            .unwrap()
            .0;
        assert_eq!(replacement.start(), 8.);
        validate(&mut selector, &replacement, &high);

        // Throughput no longer permits replacements, but BOLA still permits high additions.
        let addition = selector
            .select_single_type(candidate(list, &high), candidate(list, &low), &inventory)
            .needed_segments
            .unwrap()
            .media_segment
            .unwrap()
            .0;
        assert_eq!(addition.start(), 24.);
        validate(&mut selector, &addition, &high);
        let following = selector
            .select_single_type(candidate(list, &high), candidate(list, &low), &inventory)
            .needed_segments
            .unwrap()
            .media_segment
            .unwrap()
            .0;
        assert_eq!(following.start(), 28.);

        // Recovery may resume replacements without losing the ability to return to additions.
        let replacement = selector
            .select_single_type(candidate(list, &high), candidate(list, &high), &inventory)
            .needed_segments
            .unwrap()
            .media_segment
            .unwrap()
            .0;
        assert_eq!(replacement.start(), 12.);
    }

    #[test]
    fn selects_safe_for_replacement_and_best_for_buffer_addition() {
        let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:4\n");
        for number in 0..10 {
            text.push_str(&format!("#EXTINF:4,\nseg-{number}.m4s\n"));
        }
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            text.as_bytes(),
            Url::new("https://example.com/media.m3u8".to_owned()),
        )
        .unwrap() else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let addition_candidate = SegmentQualityContext::new(3., test_playlist_id(3));
        let replacement_candidate = SegmentQualityContext::new(2., test_playlist_id(2));
        let inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(
                    number as f64 * 4.,
                    (number + 1) as f64 * 4.,
                    SegmentQualityContext::new(1., test_playlist_id(1)),
                )
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);

        let replacement = selector.select_single_type(
            SegmentSelectionCandidate {
                variant_id: 30,
                context: addition_candidate,
                playlist: Some(list),
                is_ended: false,
            },
            SegmentSelectionCandidate {
                variant_id: 20,
                context: replacement_candidate,
                playlist: Some(list),
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(replacement.playlist_to_refresh, test_playlist_id(2));
        let replacement = replacement.needed_segments.unwrap();
        assert_eq!(replacement.variant_id, 20);
        assert_eq!(replacement.media_segment().unwrap().0.start(), 8.);

        let repeated = selector.select_single_type(
            candidate(list, &addition_candidate),
            candidate(list, &replacement_candidate),
            &inventory,
        );
        assert_eq!(
            repeated
                .needed_segments
                .unwrap()
                .media_segment
                .unwrap()
                .0
                .start(),
            8.
        );

        validate(
            &mut selector,
            replacement.media_segment().unwrap().0,
            &replacement_candidate,
        );
        let next = selector.select_single_type(
            candidate(list, &addition_candidate),
            candidate(list, &replacement_candidate),
            &inventory,
        );
        assert_eq!(
            next.needed_segments
                .unwrap()
                .media_segment
                .unwrap()
                .0
                .start(),
            12.
        );

        selector.restart_from_position(0.);
        let addition = selector.select_single_type(
            SegmentSelectionCandidate {
                variant_id: 30,
                context: addition_candidate,
                playlist: Some(list),
                is_ended: false,
            },
            SegmentSelectionCandidate {
                variant_id: 20,
                context: replacement_candidate,
                playlist: Some(list),
                is_ended: false,
            },
            &[],
        );
        let addition = addition.needed_segments.unwrap();
        assert_eq!(addition.variant_id, 30);
        assert_eq!(addition.media_segment.unwrap().0.start(), 0.);
    }

    #[test]
    fn loads_best_segments_while_requesting_missing_safe_playlist() {
        let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:4\n");
        for number in 0..10 {
            text.push_str(&format!("#EXTINF:4,\nseg-{number}.m4s\n"));
        }
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            text.as_bytes(),
            Url::new("https://example.com/media.m3u8".to_owned()),
        )
        .unwrap() else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        let addition_candidate = SegmentQualityContext::new(3., test_playlist_id(3));
        let replacement_candidate = SegmentQualityContext::new(2., test_playlist_id(2));
        let inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(
                    number as f64 * 4.,
                    (number + 1) as f64 * 4.,
                    SegmentQualityContext::new(1., test_playlist_id(1)),
                )
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);

        let while_missing = selector.select_single_type(
            candidate(list, &addition_candidate),
            SegmentSelectionCandidate {
                variant_id: 20,
                context: replacement_candidate,
                playlist: None,
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(while_missing.playlist_to_refresh(), test_playlist_id(2));
        let best_segment = while_missing.needed_segments().unwrap();
        assert_eq!(best_segment.variant_id(), 3);
        assert_eq!(best_segment.media_segment().unwrap().0.start(), 24.);

        let after_load = selector.select_single_type(
            candidate(list, &addition_candidate),
            SegmentSelectionCandidate {
                variant_id: 20,
                context: replacement_candidate,
                playlist: Some(list),
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(after_load.playlist_to_refresh(), test_playlist_id(2));
        let safe_segment = after_load.needed_segments().unwrap();
        assert_eq!(safe_segment.variant_id(), 20);
        assert_eq!(safe_segment.media_segment().unwrap().0.start(), 8.);
    }

    #[test]
    fn cached_safe_window_rules_out_older_buffered_media() {
        let best_playlist = playlist_starting_at(0, 12);
        let safe_playlist = playlist_starting_at(28, 3);
        let TopLevelPlaylist::DirectMedia(best_playlist) = &best_playlist else {
            panic!("expected direct media playlist");
        };
        let TopLevelPlaylist::DirectMedia(safe_playlist) = &safe_playlist else {
            panic!("expected direct media playlist");
        };
        let best_list = best_playlist.playlist().segment_list();
        let safe_list = safe_playlist.playlist().segment_list();
        let addition_candidate = SegmentQualityContext::new(3., test_playlist_id(3));
        let replacement_candidate = SegmentQualityContext::new(2., test_playlist_id(2));
        let mut inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(
                    number as f64 * 4.,
                    (number + 1) as f64 * 4.,
                    SegmentQualityContext::new(1., test_playlist_id(1)),
                )
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);

        let missing = selector.select_single_type(
            candidate(best_list, &addition_candidate),
            SegmentSelectionCandidate {
                variant_id: 2,
                context: replacement_candidate,
                playlist: None,
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(missing.playlist_to_refresh(), test_playlist_id(2));
        assert_eq!(missing.needed_segments().unwrap().variant_id(), 3);

        let inspected = selector.select_single_type(
            candidate(best_list, &addition_candidate),
            candidate(safe_list, &replacement_candidate),
            &inventory,
        );
        assert_eq!(inspected.playlist_to_refresh(), test_playlist_id(3));
        assert!(!selector
            .was_segment_validated(replacement_candidate.playlist_id(), &safe_list.media()[0]));

        let repeated = selector.select_single_type(
            candidate(best_list, &addition_candidate),
            SegmentSelectionCandidate {
                variant_id: 2,
                context: replacement_candidate,
                playlist: Some(safe_list),
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(repeated.playlist_to_refresh(), test_playlist_id(3));

        inventory.extend((6..8).map(|number| {
            BufferedChunk::new_for_test(
                number as f64 * 4.,
                (number + 1) as f64 * 4.,
                SegmentQualityContext::new(1., test_playlist_id(1)),
            )
        }));
        let new_opportunity = selector.select_single_type(
            SegmentSelectionCandidate {
                variant_id: addition_candidate.playlist_id().as_u32(),
                context: addition_candidate,
                playlist: None,
                is_ended: false,
            },
            SegmentSelectionCandidate {
                variant_id: 2,
                context: replacement_candidate,
                playlist: Some(safe_list),
                is_ended: false,
            },
            &inventory,
        );
        assert_eq!(new_opportunity.playlist_to_refresh(), test_playlist_id(2));
        // Use the cached replacement_candidate segment immediately, even without a addition_candidate playlist, and refresh
        // replacement_candidate alongside the segment request. No fresh-playlist confirmation is required.
        let cached_segment = new_opportunity.needed_segments().unwrap();
        assert_eq!(
            cached_segment.variant_id(),
            replacement_candidate.playlist_id().as_u32()
        );
        assert_eq!(cached_segment.media_segment().unwrap().0.start(), 28.);

        let replacement = selector.select_single_type(
            candidate(best_list, &addition_candidate),
            candidate(safe_list, &replacement_candidate),
            &inventory,
        );
        assert_eq!(replacement.playlist_to_refresh(), test_playlist_id(2));
        assert_eq!(
            replacement
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            28.
        );
    }

    #[test]
    fn safe_playlist_can_replace_a_later_buffered_chunk() {
        let best_playlist = playlist_starting_at(0, 12);
        let safe_playlist = playlist_starting_at(16, 4);
        let TopLevelPlaylist::DirectMedia(best_playlist) = &best_playlist else {
            panic!("expected direct media playlist");
        };
        let TopLevelPlaylist::DirectMedia(safe_playlist) = &safe_playlist else {
            panic!("expected direct media playlist");
        };
        let inventory: Vec<_> = (0..6)
            .map(|number| {
                BufferedChunk::new_for_test(
                    number as f64 * 4.,
                    (number + 1) as f64 * 4.,
                    SegmentQualityContext::new(1., test_playlist_id(1)),
                )
            })
            .collect();
        let mut selector = NextSegmentSelector::new(0.);
        let result = selector.select_single_type(
            candidate(
                best_playlist.playlist().segment_list(),
                &SegmentQualityContext::new(3., test_playlist_id(3)),
            ),
            candidate(
                safe_playlist.playlist().segment_list(),
                &SegmentQualityContext::new(2., test_playlist_id(2)),
            ),
            &inventory,
        );
        assert_eq!(result.playlist_to_refresh(), test_playlist_id(2));
        assert_eq!(
            result
                .needed_segments()
                .unwrap()
                .media_segment()
                .unwrap()
                .0
                .start(),
            16.
        );
    }

    #[test]
    fn requests_selected_playlist_before_advancing_cursor() {
        let mut selector = NextSegmentSelector::new(0.);
        let replacement_candidate = SegmentQualityContext::new(2., test_playlist_id(2));
        let addition_candidate = SegmentQualityContext::new(3., test_playlist_id(3));
        let missing = |context: &SegmentQualityContext| SegmentSelectionCandidate {
            variant_id: context.playlist_id().as_u32(),
            context: *context,
            playlist: None,
            is_ended: false,
        };
        let inventory = vec![
            BufferedChunk::new_for_test(
                0.,
                6.,
                SegmentQualityContext::new(1., test_playlist_id(1)),
            ),
            BufferedChunk::new_for_test(
                6.,
                10.,
                SegmentQualityContext::new(1., test_playlist_id(1)),
            ),
        ];

        let replacement = selector.select_single_type(
            missing(&addition_candidate),
            missing(&replacement_candidate),
            &inventory,
        );
        assert_eq!(replacement.playlist_to_refresh, test_playlist_id(2));
        assert!(replacement.needed_segments.is_none());
        assert_eq!(selector.segment_cursor.current_cursor, 0.);

        let addition = selector.select_single_type(
            missing(&addition_candidate),
            missing(&replacement_candidate),
            &[],
        );
        assert_eq!(addition.playlist_to_refresh, test_playlist_id(3));
        assert!(addition.needed_segments.is_none());
        assert_eq!(selector.segment_cursor.current_cursor, 0.);
    }

    #[test]
    fn cursor_restart_reconsiders_buffered_coverage_and_preserves_playlist_identity() {
        let mut text =
            String::from("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n");
        for number in 0..10 {
            text.push_str(&format!("#EXTINF:4,\nseg-{number}.m4s\n"));
        }
        let TopLevelPlaylist::DirectMedia(playlist) = TopLevelPlaylist::parse(
            text.as_bytes(),
            Url::new("https://example.com/high.m3u8".to_owned()),
        )
        .unwrap() else {
            panic!("expected direct media playlist");
        };
        let list = playlist.playlist().segment_list();
        for (has_replacement, seek_position, expected_start, change_media) in [
            // The supplied 24-28s segment has not appeared in the buffer.
            (false, 4., 24., false),
            (true, 4., 12., false),
            (false, 30., 28., false),
            (false, 4., 24., true),
        ] {
            let context = SegmentQualityContext::new(2., test_playlist_id(2));
            let inventory: Vec<_> = (0..6)
                .map(|number| {
                    BufferedChunk::new_for_test(
                        number as f64 * 4.,
                        (number + 1) as f64 * 4.,
                        if has_replacement {
                            SegmentQualityContext::new(1., test_playlist_id(1))
                        } else {
                            context
                        },
                    )
                })
                .collect();
            let mut selectors = NextSegmentSelectors::new(0.);
            let selector = selectors.get_mut(MediaType::Video);
            let first = selector
                .select_single_type(
                    candidate(list, &context),
                    candidate(list, &context),
                    &inventory,
                )
                .needed_segments
                .unwrap();
            let init_segment_id = first.init_segment().unwrap().id();
            assert_eq!(first.media_segment().unwrap().1, Some(init_segment_id));
            selector.validate_init(context.playlist_id(), init_segment_id);
            validate(selector, first.media_segment().unwrap().0, &context);

            selector.restart_from_position(seek_position - 0.2);
            let context =
                SegmentQualityContext::new(2., test_playlist_id(if change_media { 3 } else { 2 }));
            let next = selector
                .select_single_type(
                    candidate(list, &context),
                    candidate(list, &context),
                    &inventory,
                )
                .needed_segments
                .unwrap();
            assert_eq!(next.media_segment().unwrap().0.start(), expected_start);
            assert_eq!(next.init_segment.is_some(), change_media);
            assert_eq!(next.media_segment().unwrap().1, Some(init_segment_id));
            validate(selector, next.media_segment().unwrap().0, &context);

            let following = selector
                .select_single_type(
                    candidate(list, &context),
                    candidate(list, &context),
                    &inventory,
                )
                .needed_segments
                .unwrap();
            assert_eq!(
                following.media_segment.unwrap().0.start(),
                expected_start + 4.
            );
        }
    }

    #[test]
    fn above_throughput_switch_can_continue_after_buffer_without_replacement() {
        let mut selector = NextSegmentSelector::new(0.);
        let buffered = vec![
            BufferedChunk::new_for_test(
                0.,
                6.,
                SegmentQualityContext::new(1., test_playlist_id(1)),
            ),
            BufferedChunk::new_for_test(
                6.,
                10.,
                SegmentQualityContext::new(1., test_playlist_id(1)),
            ),
        ];
        let higher_quality = SegmentQualityContext::new(2., test_playlist_id(2));

        let result = selector.select_single_type(
            SegmentSelectionCandidate {
                variant_id: 3,
                context: SegmentQualityContext::new(3., test_playlist_id(3)),
                playlist: None,
                is_ended: false,
            },
            SegmentSelectionCandidate {
                variant_id: 2,
                context: higher_quality,
                playlist: None,
                is_ended: false,
            },
            &buffered,
        );
        assert_eq!(result.playlist_to_refresh(), test_playlist_id(2));
        assert_eq!(selector.find_contiguous_buffer_end(&buffered), 10.);
    }

    #[test]
    fn fast_quality_switch_requires_the_minimum_lead() {
        for (lead, duration, replacement_allowed) in [
            (3., 2., false),
            (3.01, 2., true),
            (4., 6., false),
            (6., 6., false),
            (6.01, 6., true),
        ] {
            let mut selector = NextSegmentSelector::new(0.);
            let low = SegmentQualityContext::new(1., test_playlist_id(1));
            let buffered = vec![
                BufferedChunk::new_for_test(0., lead, low),
                BufferedChunk::new_for_test(lead, lead + duration, low),
            ];
            let result = selector.select_single_type(
                SegmentSelectionCandidate {
                    variant_id: 3,
                    context: SegmentQualityContext::new(3., test_playlist_id(3)),
                    playlist: None,
                    is_ended: false,
                },
                SegmentSelectionCandidate {
                    variant_id: 2,
                    context: SegmentQualityContext::new(2., test_playlist_id(2)),
                    playlist: None,
                    is_ended: false,
                },
                &buffered,
            );
            // A permitted replacement needs its playlist; otherwise follow the addition playlist.
            assert_eq!(
                result.playlist_to_refresh(),
                test_playlist_id(if replacement_allowed { 2 } else { 3 }),
                "lead={lead}, duration={duration}",
            );
            assert_eq!(
                selector.find_contiguous_buffer_end(&buffered),
                lead + duration
            );
        }
    }

    #[test]
    fn segment_cursor_skips_trailing_zero_duration_segment() {
        let playlist = r#"#EXTM3U
#EXT-X-TARGETDURATION:3
#EXTINF:3,
seg-0.m4s
#EXTINF:0,
seg-1.m4s
"#;
        let parsed = TopLevelPlaylist::parse(
            playlist.as_bytes(),
            Url::new("https://example.com/media.m3u8".to_owned()),
        )
        .unwrap();
        let TopLevelPlaylist::DirectMedia(ref playlist) = parsed else {
            panic!("expected direct media playlist");
        };
        let segments = playlist.playlist().segment_list().media();
        let mut cursor = SegmentCursor::new(2.5);

        let next = cursor.get_next(segments, 10.).unwrap();
        assert_eq!(next.sequence(), 0);

        cursor.move_cursor(3.);
        assert!(cursor.get_next(segments, 10.).is_none());
    }
}
