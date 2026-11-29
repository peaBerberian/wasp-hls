use crate::{
    bindings::JsTimeRanges,
    bindings::{MediaType, TimescaledTimestamp},
    parser::MediaPlaylistPermanentId,
    utils::logger::*,
};

/// Structure allowing to identify the quality represented by a given segment.
///
/// This metadata then allows to perform advanced optimizations such as avoiding the loading of
/// media data where segments of higher quality already exists.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SegmentQualityContext {
    /// Indicator of the desirability of the variant selected when loading this segment.
    /// A higher number meaning a higher quality.
    ///
    /// Note that despite containing the word "score" it isn't necesserarily linked to the `SCORE`
    /// HLS attribute of that variant.
    variant_score: f64,

    /// Identifier for the segment's `MediaPlaylist`.
    ///
    /// Allows to indicate that this is the same quality than another `SegmentQualityContext` whose
    /// `variant_score` is higher/lower (e.g. the variant could have changed but the media of the
    /// current type, not).
    playlist_id: MediaPlaylistPermanentId,
}

impl SegmentQualityContext {
    /// Create a new `SegmentQualityContext`, by giving a "quality score" of its corresponding
    /// variant (higher is better) and a `playlist_id` to identify uniquely its linked MediaPlaylist.
    pub(crate) fn new(variant_score: f64, playlist_id: MediaPlaylistPermanentId) -> Self {
        Self {
            variant_score,
            playlist_id,
        }
    }

    /// Returns the `variant_score` of the linked segment, which is basically an hint of the
    /// desirability of the segment's linked variant - higher is better.
    ///
    /// Note that two segments could have a different linked `variant_score` but be of the same
    /// quality. Please also call the `playlist_id` method to check if the segment comes from the
    /// same `MediaPlaylist`.
    pub(crate) fn variant_score(&self) -> f64 {
        self.variant_score
    }

    /// Returns the identifier for the `MediaPlaylist` linked to this segment.
    pub(crate) fn playlist_id(&self) -> MediaPlaylistPermanentId {
        self.playlist_id
    }
}

/// Information on a single chunk, present in the buffer at least partially.
pub(crate) struct BufferedChunk {
    /// Identifier for the segment represented by this `BufferedChunk` object.
    /// Note that a same segment can be splitted into multiple chunks, in which
    /// case they will have the same `id`
    id: u64,

    /// Media start of the segment, as a playlist time in seconds, according to its `MediaPlaylist`
    playlist_start: f64,

    /// Media end of the segment, as a playlist time in seconds, according to its `MediaPlaylist`
    playlist_end: f64,

    /// Supposed start, as a playlist time in seconds, the chunk is thought to have started at
    /// initially in the buffer.
    ///
    /// Note that as the buffer is in media time but this value is in playlist time, conversions
    /// between the two are performed behind the hood by the `SegmentInventory`.
    start: f64,

    /// Supposed end, as a playlist time in seconds, the chunk is thought to have ended at initially
    /// in the buffer.
    ///
    /// Note that as the buffer is in media time but this value is in playlist time, conversions
    /// between the two are performed behind the hood by the `SegmentInventory`.
    end: f64,

    /// Last seen media start of the segment in the buffer, as a playlist time in seconds.
    /// It can be different than `start` due to buffer garbage collection.
    ///
    /// Note that as the buffer is in media time but this value is in playlist time, conversions
    /// between the two are performed behind the hood by the `SegmentInventory`.
    last_buffered_start: f64,

    /// Last seen media end of the segment in the buffer, as a playlist time in seconds.
    /// It can be different than `end` due to buffer garbage collection.
    ///
    /// Note that as the buffer is in media time but this value is in playlist time, conversions
    /// between the two are performed behind the hood by the `SegmentInventory`.
    last_buffered_end: f64,

    /// If `false`, the segment's boundaries in the buffer has not been initially verified.
    /// When it is, it is set to `true` and the evolution of the time boundaries of that segment
    /// is then regularly verified.
    ///
    /// We prefer performing a first check that `start` and `end` are coherent before integrating
    /// the segment in the whole core `SegmentInventory` logic to ensure we're not too impacted
    /// by curious browser behavior where a segment would be immediately made partial.
    // TODO: Separate pending append metadata from confirmed buffer entries. This flag currently
    // makes one entry represent both. The inventory still needs timing checks after an append,
    // but whether supplied data may be loaded again belongs to SegmentLoadingHistory.
    validated: bool,

    /// This chunk is considered "dirty" in this inventory: something happened, like e.g.
    /// an append failure, or an especially ugly orverlap, making the actual confidence
    /// of whether that chunk correspond to the anounced data or whether it should be considered
    /// as a fully-appended segment doubtful.
    dirty: bool,

    /// Indicator of the desirability of the current quality a higher number
    /// meaning a higher quality.
    variant_score: f64,

    /// Identifier for the corresponding quality
    playlist_id: MediaPlaylistPermanentId,

    /// HLS discontinuity sequence associated to the segment.
    discontinuity_sequence: u32,

    /// Parsed precise segment start, when known.
    precise_start: Option<TimescaledTimestamp>,

    /// Parsed precise segment end, when known.
    precise_end: Option<TimescaledTimestamp>,
}

impl BufferedChunk {
    fn new(metadata: BufferedSegmentMetadata, id: u64) -> Self {
        BufferedChunk {
            end: metadata.end,
            id,
            variant_score: metadata.context.variant_score,
            start: metadata.start,
            playlist_id: metadata.context.playlist_id,
            discontinuity_sequence: metadata.discontinuity_sequence,
            playlist_start: metadata.playlist_start,
            playlist_end: metadata.playlist_end,
            last_buffered_end: metadata.end,
            last_buffered_start: metadata.start,
            validated: false,
            dirty: false,
            precise_start: None,
            precise_end: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(start: f64, end: f64, context: SegmentQualityContext) -> Self {
        Self::new(
            BufferedSegmentMetadata {
                playlist_start: start,
                playlist_end: end,
                discontinuity_sequence: 0,
                start,
                end,
                context,
            },
            0,
        )
    }

    /// Returns media start of the segment, in seconds, according to its `MediaPlaylist`.
    pub(crate) fn playlist_start(&self) -> f64 {
        self.playlist_start
    }

    /// Returns media end of the segment, in seconds, according to its `MediaPlaylist`.
    pub(crate) fn playlist_end(&self) -> f64 {
        self.playlist_end
    }

    /// Returns estimated current playlist start of the segment, in seconds, after we last
    /// synchronized it with the actual content of the buffer.
    pub(crate) fn last_buffered_start(&self) -> f64 {
        self.last_buffered_start
    }

    /// Returns estimated current playlist end of the segment, in seconds, after we last
    /// synchronized it with the actual content of the buffer.
    pub(crate) fn last_buffered_end(&self) -> f64 {
        self.last_buffered_end
    }

    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether the last reported buffered bounds cover `start` to `end`, in playlist seconds.
    /// Up to `tolerance` seconds can be missing at each end.
    /// This only checks the bounds, not the quality or whether this entry is dirty.
    pub(crate) fn covers_range(&self, start: f64, end: f64, tolerance: f64) -> bool {
        start >= end
            || (self.last_buffered_start < self.last_buffered_end
                && self.last_buffered_start - start <= tolerance
                && end - self.last_buffered_end <= tolerance)
    }

    pub(crate) fn is_worse_than(&self, context: &SegmentQualityContext) -> bool {
        context.variant_score > self.variant_score && context.playlist_id != self.playlist_id
    }

    pub(crate) fn is_better_than(&self, context: &SegmentQualityContext) -> bool {
        context.variant_score < self.variant_score && context.playlist_id != self.playlist_id
    }

    pub(crate) fn is_quality_equal(&self, context: &SegmentQualityContext) -> bool {
        context.variant_score == self.variant_score || context.playlist_id == self.playlist_id
    }

    /// Returns the `variant_score` of the linked segment, which is basically an hint of the
    /// desirability of the segment's linked variant - higher is better.
    ///
    /// Note that two segments could have a different linked `variant_score` but be of the same
    /// quality. Please also call the `playlist_id` method to check if the segment comes from the
    /// same `MediaPlaylist`.
    pub(crate) fn variant_score(&self) -> f64 {
        self.variant_score
    }

    /// Identifier for the segment's `MediaPlaylist`.
    ///
    /// Allows to indicate that this is the same quality than another `SegmentQualityContext` whose
    /// `variant_score` is higher/lower (e.g. the variant could have changed but the media of the
    /// current type, not).
    pub(crate) fn playlist_id(&self) -> MediaPlaylistPermanentId {
        self.playlist_id
    }

    pub(crate) fn discontinuity_sequence(&self) -> u32 {
        self.discontinuity_sequence
    }

    fn precise_start(&self) -> Option<TimescaledTimestamp> {
        self.precise_start
    }

    fn precise_end(&self) -> Option<TimescaledTimestamp> {
        self.precise_end
    }

    fn set_precise_timing(
        &mut self,
        precise_start: Option<TimescaledTimestamp>,
        precise_end: Option<TimescaledTimestamp>,
    ) {
        self.precise_start = precise_start;
        self.precise_end = precise_end;
    }
}

const FLOAT_TOLERANCE: f64 = 0.01;

/// Keep track of every media segments downloaded and currently in the linked media
/// buffer.
///
/// The main point of this struct is to know which segments are already pushed to
/// the corresponding media buffer, of which variant, and which have been
/// garbage-collected since by the browser (and thus may need to be re-loaded).
// TODO: Update this description after separating the roles: inventory estimates current buffered
// data and its segment metadata; SegmentLoadingHistory decides when supplied segments may reload.
pub(super) struct SegmentInventory {
    /// All the media segments which should be currently in the browser's
    /// memory, in chronological order
    /// This `Vec` contains objects, each being related to a single downloaded
    /// chunk or segment which is at least partially added in the media buffer.
    // TODO: Keep pending appends separate so this list describes current buffer coverage rather
    // than also including data that has only been scheduled for appending.
    inventory: Vec<BufferedChunk>,

    /// The concerned media type. This is just used for logs.
    media_type: MediaType,

    /// Identifier for the next inserted media segment.
    next_segment_id: u64,
}

impl SegmentInventory {
    /// Create a new `SegmentInventory` linked to a `SourceBuffer` of the corresponding
    /// `MediaType`.
    ///
    /// When created, the `SegmentInventory` will initially be empty. Segments should be inserted
    /// to it through the `insert_segment` method as soon as it is being pushed to the
    /// `SourceBuffer`, `validate_segment` should then be called after that push operation
    /// succeeds, to ensure that the `SegmentInventory` knows where that segment is initially
    /// buffered.
    pub(super) fn new(media_type: MediaType) -> Self {
        Self {
            inventory: vec![],
            media_type,
            next_segment_id: 0,
        }
    }

    /// Reset the whole inventory.
    pub(super) fn reset(&mut self) {
        self.inventory = vec![];
    }

    /// Once a segment push operation has finished, call this method with the
    /// current `TimeRanges` object from the corresponding MSE `SourceBuffer`
    /// and the `id` of the segment that had been announced before the push.
    ///
    /// This allows the `SegmentInventory` to reconcile that announced segment
    /// with the buffered ranges actually reported by the browser, whether the
    /// push operation succeeded entirely or failed after partially appending
    /// media data.
    ///
    /// We talk here about a "correction" because the expected start and end of
    /// the segment can be a little different from what the lower-level buffer
    /// advertises, this is what we're computing here.
    pub(super) fn reconcile_push_result(
        &mut self,
        seg_id: u64,
        buffered: &JsTimeRanges,
        media_offset: f64,
        success: bool,
    ) {
        self.synchronize(buffered, media_offset);
        let seg_idx = self
            .inventory
            .iter()
            .position(|seg| !seg.validated && seg.id == seg_id);
        if seg_idx.is_none() {
            return;
        }

        let seg_idx = seg_idx.unwrap();
        let seg = self.inventory.get(seg_idx).unwrap();

        let media_range =
            buffered
                .into_iter()
                .fold(None, |acc: Option<(f64, f64)>, media_range| {
                    let curr_overlap_size = buffered_overlap_size(seg, media_range, media_offset);
                    if curr_overlap_size > 0. {
                        if let Some(previous) = acc {
                            if buffered_overlap_size(seg, previous, media_offset)
                                > curr_overlap_size
                            {
                                acc
                            } else {
                                Some(media_range)
                            }
                        } else {
                            Some(media_range)
                        }
                    } else {
                        acc
                    }
                });

        if media_range.is_none() {
            let seg = self.inventory.get(seg_idx).unwrap();
            if success {
                log_warn!(
                    "SI: Buffered range of pushed segment not found (s:{}, e:{})",
                    seg.start,
                    seg.end,
                );
                let seg = self.inventory.get_mut(seg_idx).unwrap();
                seg.validated = true;
            } else {
                log_info!("SI: Failed pushed {} segment not found in buffered ranges, removing it from inventory (s:{}, e:{})",
                    self.media_type, seg.start, seg.end
                );
                self.inventory.remove(seg_idx);
            }
            return;
        }
        let (media_range_start, media_range_end) = media_range.unwrap();
        let range_start = media_range_start - media_offset;
        let range_end = media_range_end - media_offset;
        let prev_seg = if seg_idx == 0 {
            None
        } else {
            self.inventory.get(seg_idx - 1)
        };
        let next_seg = self.inventory.get(seg_idx + 1);
        let start_correction = match prev_seg {
            None => guess_start_correction_from_range_start(seg, range_start, self.media_type),
            Some(prev) => {
                let prev_buff_end = prev.last_buffered_end;

                if prev_buff_end + 0.01 >= seg.start {
                    // Those two segments seems contiguous
                    if range_start >= prev_buff_end {
                        // The current range starts after the previous segment
                        // Should not happen but still handle it
                        log_warn!(
                            "SI: Current {} range starts after previous contiguous segment (rs: {}, pe:{}",
                                self.media_type, range_start, prev_buff_end
                        );
                        range_start - seg.start
                    } else if f64::abs(prev_buff_end - seg.start) < 0.4 {
                        if seg.start < prev_buff_end {
                            // The current segment might have overlapped the previous one.
                            0.
                        } else {
                            // Let's say this segment starts where the previous one ends
                            prev_buff_end - seg.start
                        }
                    } else {
                        // Both segments should not have been contiguous yet they are
                        log_warn!(
                            "SI: {} segments are unexpectedly contiguous (ps:{}, pe:{}, s:{}, e:{})",
                            self.media_type, prev.last_buffered_start, prev_buff_end, seg.start, seg.end
                        );
                        0.
                    }
                } else if range_start < prev_buff_end {
                    // Segments are not contiguous yet the range starts before the previous one.
                    // Weird but OK
                    log_warn!(
                        "SI: {} range unexpectedly include previous segment (rs: {}, ps: {}, pe:{}, s:{})",
                        self.media_type, range_start, prev.last_buffered_start, prev_buff_end, seg.start
                    );
                    0.
                } else {
                    // Segments are not contiguous and the range is after the previous segment:
                    // The current segment is the first one of the range.
                    guess_start_correction_from_range_start(seg, range_start, self.media_type)
                }
            }
        };

        let end_correction = match next_seg {
            None => guess_end_correction_from_range_end(seg, range_end, self.media_type),
            Some(next) => {
                let next_buf_start = next.last_buffered_start;

                if seg.end + 0.01 >= next_buf_start {
                    // Those two segments seems contiguous
                    if range_end < next_buf_start {
                        // The current range ends before the next segment
                        // Should not happen but still handle it
                        log_warn!(
                            "SI: Current {} range ends before next contiguous segment (re: {}, ns:{}",
                                self.media_type, range_end, next_buf_start
                        );
                        range_end - seg.end
                    } else if f64::abs(next_buf_start - seg.end) < 0.4 {
                        if seg.end > next_buf_start {
                            // The current segment might have overlapped the next one.
                            0.
                        } else {
                            // Let's say this segment ends where the next one starts
                            next_buf_start - seg.end
                        }
                    } else {
                        // Both segments should not have been contiguous yet they are
                        log_warn!(
                            "SI: {} segments are unexpectedly contiguous (s:{}, e:{}, ns:{}, ne:{})",
                            self.media_type, seg.start, seg.end, next_buf_start, next.last_buffered_end
                        );
                        0.
                    }
                } else if range_end > next_buf_start {
                    // Segments are not contiguous yet the range ends after the next one.
                    // Weird but OK
                    log_warn!(
                        "SI: {} range unexpectedly include next segment (re: {}, ns:{}, e:{})",
                        self.media_type,
                        range_end,
                        next_buf_start,
                        seg.end,
                    );
                    0.
                } else {
                    // Segments are not contiguous and the range ends before the next segment:
                    // The current segment is the last one of the range.
                    guess_end_correction_from_range_end(seg, range_end, self.media_type)
                }
            }
        };

        let seg = self.inventory.get_mut(seg_idx).unwrap();
        seg.start += start_correction;
        seg.end += end_correction;

        if f64::abs(start_correction) >= 0.05 || f64::abs(end_correction) >= 0.05 {
            log_debug!(
                "SI: corrected {} segment (s:{}, e:{}, cs:{}, ce:{})",
                self.media_type,
                seg.start,
                seg.end,
                start_correction,
                end_correction,
            );
        }

        seg.validated = true;
        seg.last_buffered_start = seg.start;
        seg.last_buffered_end = seg.end;
        if !success {
            // TODO: Keep this choice about the accuracy of the inventory, not the cost of a
            // possible reload described below. Reload decisions belong to SegmentLoadingHistory.
            //
            // Push operation failed, let's base ourselves on the current
            // announced buffered time ranges here.
            //
            // In cases where the push operation succeeded, we don't synchronize
            // right at validation time because there's a very small risk that
            // the buffered time range is not up-to-date, in which case we might
            // falsely consider it as garbage-collected by the browser.
            // Having the same problem when the push operation failed is less
            // problematic: reloading the segment in such rare conditions is not
            // that much of an issue - and we would consequently prefer having
            // the real buffered range sooner.
            //
            // TODO This might maybe be improved, as we still want the
            // `SegmentInventory` to reflect as much as possible the real
            // buffered time ranges, even when the operation failed.
            self.synchronize(buffered, media_offset);
        }
    }

    /// Push a new segment to the `SegmentInventory`.
    ///
    /// This should be done any time a segment just began to be pushed to the `SourceBuffer`. It
    /// allows the `SegmentInventory` to construct its representation of buffered segments.
    pub(super) fn insert_segment(&mut self, metadata: BufferedSegmentMetadata) -> u64 {
        let segment_id = self.next_segment_id;
        self.next_segment_id += 1;
        let start = metadata.start;
        let end = metadata.end;
        if start >= end {
            log_warn!(
                "SI: Invalid {} chunked inserted: start ({}) inferior or equal to ({})",
                self.media_type,
                start,
                end,
            );
            return segment_id;
        }

        // Operations which will need to be performed at the end on the inventory to include the
        // segment.
        //
        // Those operations __SHOULD__ be performed from last-to-first as it may remove elements
        // (and as such, move indexes around).
        let mut updates: Vec<PendingBufferedChunkModificationTask> = vec![];
        let mut insertion_task: Option<PendingBufferChunkInsertionTask> = None;

        // Searching in antechronological order, look for first segment with start inferior or
        // equal to the one we want to push.
        let compared_pos = self
            .inventory
            .iter()
            .rev()
            .position(|s| s.start <= start)
            .map(|pos| self.inventory.len() - 1 - pos);

        if let Some(base_idx) = compared_pos {
            let base_seg = self.inventory.get(base_idx).unwrap();
            if base_seg.end <= start {
                // `base_seg` starts before and end before

                // our segment is after, push it after this one
                //
                // Case 1:
                //   base_seg      : |------|
                //   new_segment   :        |======|
                //   ===>          : |------|======|
                //
                // Case 2:
                //   base_seg      : |------|
                //   new_segment   :          |======|
                //   ===>          : |------| |======|
                log_debug!(
                    "SI: Pushing {} segment strictly after previous one (s:{}, e:{}, pe: {}).",
                    self.media_type,
                    start,
                    end,
                    base_seg.end,
                );
                insertion_task = Some(PendingBufferChunkInsertionTask::Insert(base_idx + 1));
                updates.extend(check_next_overlapping_segments(
                    start,
                    end,
                    base_idx + 1,
                    self.inventory.as_slice(),
                    self.media_type,
                ));
            } else if f64::abs(base_seg.start - start) < 0.01 {
                // `base_seg` starts at the same time and end before
                if base_seg.end <= end {
                    // In those cases, replace
                    //
                    // Case 1:
                    //  base_seg      : |-------|
                    //  new_segment   : |=======|
                    //  ===>          : |=======|
                    //
                    // Case 2:
                    //  base_seg      : |-------|
                    //  new_segment   : |==========|
                    //  ===>          : |==========|
                    log_debug!(
                        "SI: {} segment pushed replace another one (s:{}, e:{}, pe:{})",
                        self.media_type,
                        start,
                        end,
                        base_seg.end,
                    );
                    insertion_task = Some(PendingBufferChunkInsertionTask::Replace(base_idx));
                    updates.extend(check_next_overlapping_segments(
                        start,
                        end,
                        base_idx + 1,
                        self.inventory.as_slice(),
                        self.media_type,
                    ));
                } else {
                    // The previous segment starts at the same time and finishes
                    // after the new segment.
                    // Update the start of the previous segment and put the new
                    // segment before.
                    //
                    // Case 1:
                    //  base_seg      : |------------|
                    //  new_segment   : |==========|
                    //  ===>          : |==========|-|
                    log_debug!(
                            "SI: {} segment pushed ends before another with the same start (s:{}, e:{}, pe:{})",
                            self.media_type, start, end, base_seg.end
                    );
                    insertion_task = Some(PendingBufferChunkInsertionTask::Insert(base_idx));
                    updates.push(PendingBufferedChunkModificationTask::UpdateStart {
                        index: base_idx,
                        start: end,
                    });
                }
            } else if base_seg.end <= end {
                // our segment has a "complex" relation with this one,
                // update the old one end and add this one after it.
                //
                // Case 1:
                //  base_seg      : |-------|
                //  new_segment   :    |======|
                //  ===>          : |--|======|
                //
                // Case 2:
                //  base_seg      : |-------|
                //  new_segment   :    |====|
                //  ===>          : |--|====|
                log_debug!(
                    "SI: {} segment pushed updates end of previous one (s:{}, e:{}, ps: {}, pe:{})",
                    self.media_type,
                    start,
                    end,
                    base_seg.start,
                    base_seg.end,
                );

                updates.push(PendingBufferedChunkModificationTask::UpdateEnd {
                    index: base_idx,
                    end: start,
                });
                insertion_task = Some(PendingBufferChunkInsertionTask::Insert(base_idx + 1));
                updates.extend(check_next_overlapping_segments(
                    start,
                    end,
                    base_idx + 1,
                    self.inventory.as_slice(),
                    self.media_type,
                ));
            } else {
                // The previous segment completely recovers the new segment.
                // Split the previous segment into two segments, before and after
                // the new segment.
                //
                // Case 1:
                //  base_seg      : |---------|
                //  new_segment   :    |====|
                //  ===>          : |--|====|-|
                log_warn!(
                        "SI: {} segment pushed is contained in a previous one  (s:{}, e:{}, ns:{}, ne: {})",
                        self.media_type, start, end, base_seg.start, base_seg.end
                );
                // Note: this sadly means we're doing as if
                // that chunk is present two times.
                // Thankfully, this scenario should be
                // fairly rare.
                insertion_task = Some(PendingBufferChunkInsertionTask::InsertInside {
                    index: base_idx,
                    split_1_end: start,
                    split_2_start: end,
                });
            }
        }

        if insertion_task.is_none() {
            // if we got here, we are at the first segment
            // check bounds of the previous first segment
            if let Some(first_seg) = self.inventory.first() {
                if first_seg.start >= end {
                    // our segment is before, put it before
                    //
                    // Case 1:
                    //  first_seg     :      |----|
                    //  new_segment   : |====|
                    //  ===>          : |====|----|
                    //
                    // Case 2:
                    //  first_seg     :        |----|
                    //  new_segment   : |====|
                    //  ===>          : |====| |----|
                    log_debug!(
                        "SI: {} segment pushed comes before all previous ones (s:{}, e:{}, fs:{})",
                        self.media_type,
                        start,
                        end,
                        first_seg.start,
                    );
                    insertion_task = Some(PendingBufferChunkInsertionTask::Insert(0));
                } else if first_seg.end <= end {
                    // Our segment is bigger, replace the first
                    //
                    // Case 1:
                    //  first_seg     :   |---|
                    //  new_segment   : |=======|
                    //  ===>          : |=======|
                    //
                    // Case 2:
                    //  first_seg     :   |-----|
                    //  new_segment   : |=======|
                    //  ===>          : |=======|
                    log_debug!(
                            "SI: {} Segment pushed starts before and completely recovers the previous first one (s:{}, e:{}, fs:{}, fe:{})",
                            self.media_type, start, end, first_seg.start, first_seg.end
                    );
                    insertion_task = Some(PendingBufferChunkInsertionTask::Replace(0));
                    updates.extend(check_next_overlapping_segments(
                        start,
                        end,
                        1,
                        self.inventory.as_slice(),
                        self.media_type,
                    ));
                } else {
                    // our segment has a "complex" relation with the first one,
                    // update the old one start and add this one before it.
                    //
                    // Case 1:
                    //  first_seg     :    |------|
                    //  new_segment   : |======|
                    //  ===>          : |======|--|
                    log_debug!(
                        "SI: {} segment pushed start of the next one (s:{}, e:{}, ns:{}, ne: {})",
                        self.media_type,
                        start,
                        end,
                        first_seg.start,
                        first_seg.end,
                    );
                    updates.push(PendingBufferedChunkModificationTask::UpdateStart {
                        index: 0,
                        start: end,
                    });
                    insertion_task = Some(PendingBufferChunkInsertionTask::Insert(0));
                }
            } else {
                log_debug!(
                    "SI: first {} segment pushed (s:{}, e:{})",
                    self.media_type,
                    start,
                    end,
                );
                insertion_task = Some(PendingBufferChunkInsertionTask::Insert(0));
            }
        }

        self.process_pending_updates(updates);

        match insertion_task {
            Some(PendingBufferChunkInsertionTask::Replace(index)) => {
                self.inventory[index] = BufferedChunk::new(metadata, segment_id);
            }
            Some(PendingBufferChunkInsertionTask::Insert(index)) => {
                self.inventory
                    .insert(index, BufferedChunk::new(metadata, segment_id));
            }
            Some(PendingBufferChunkInsertionTask::InsertInside { index, .. }) => {
                if let Some(seg) = self.inventory.get_mut(index) {
                    let duplicated = BufferedSegmentMetadata {
                        playlist_start: seg.playlist_start,
                        playlist_end: seg.playlist_end,
                        discontinuity_sequence: seg.discontinuity_sequence,
                        start: end,
                        end: seg.end,
                        context: SegmentQualityContext {
                            variant_score: seg.variant_score,
                            playlist_id: seg.playlist_id,
                        },
                    };
                    let mut duplicated_after = BufferedChunk::new(duplicated, seg.id);
                    duplicated_after.dirty = seg.dirty;
                    seg.end = start;
                    self.inventory
                        .insert(index + 1, BufferedChunk::new(metadata, segment_id));
                    self.inventory.insert(index + 2, duplicated_after);
                } else {
                    log_error!("SI: unfound index when inserting inside");
                }
            }
            None => {
                log_warn!("SI: wanted segment not inserted");
            }
        }
        self.clean_up();
        segment_id
    }

    /// Returns the whole inventory.
    ///
    /// To get a list synchronized with what a media buffer actually has buffered
    /// you might want to call `synchronize_buffered` before calling this method.
    pub(super) fn inventory(&self) -> &[BufferedChunk] {
        self.inventory.as_slice()
    }

    pub(super) fn update_precise_timing(
        &mut self,
        seg_id: u64,
        precise_start: Option<TimescaledTimestamp>,
        precise_end: Option<TimescaledTimestamp>,
    ) {
        if let Some(seg) = self
            .inventory
            .iter_mut()
            .find(|seg| seg.id == seg_id && !seg.validated)
        {
            seg.set_precise_timing(precise_start, precise_end);
        }
    }

    pub(super) fn infer_probable_base_dts(
        &self,
        playlist_start: f64,
        playlist_end: f64,
        discontinuity_sequence: u32,
    ) -> Option<TimescaledTimestamp> {
        const BOUNDARY_TOLERANCE: f64 = 0.05;

        let same_discontinuity =
            |seg: &&BufferedChunk| matches_discontinuity(seg, discontinuity_sequence);

        // Primary: find a segment that describes the same playlist window.
        //
        // Both boundaries must be within BOUNDARY_TOLERANCE of the requested window.
        // In HLS, playlist timestamps are rounded, so an exact match is unreliable;
        // the tolerance accommodates that without admitting unrelated segments.
        //
        // When multiple candidates pass (e.g. two entries for the same segment after
        // a playlist refresh), we prefer the one whose playlist_start is closest to
        // ours as a tiebreaker — that is the most direct match.
        let same_window_anchor = self
            .inventory
            .iter()
            .filter(same_discontinuity)
            .filter(|seg| {
                (seg.playlist_start - playlist_start).abs() <= BOUNDARY_TOLERANCE
                    && (seg.playlist_end - playlist_end).abs() <= BOUNDARY_TOLERANCE
            })
            .filter_map(|seg| {
                seg.precise_start()
                    .map(|precise_start| (seg.playlist_start, precise_start))
            })
            .min_by(|a, b| {
                let da = (a.0 - playlist_start).abs();
                let db = (b.0 - playlist_start).abs();
                da.total_cmp(&db)
            })
            .map(|(_, precise_start)| precise_start);

        if let Some(anchor) = same_window_anchor {
            return Some(anchor);
        }

        // Fallback: use the precise end of the segment that ends right before ours.
        //
        // This gives a continuity point when no same-window entry exists yet (e.g.
        // the segment is being appended for the first time). We require the
        // predecessor's playlist_end to be within BOUNDARY_TOLERANCE of our
        // playlist_start, so we never anchor from a segment that left a real gap.
        self.inventory
            .iter()
            .filter(same_discontinuity)
            .filter(|seg| (seg.playlist_end - playlist_start).abs() <= BOUNDARY_TOLERANCE)
            .filter_map(|seg| {
                seg.precise_end()
                    .map(|precise_end| (seg.playlist_end, precise_end))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, precise_end)| precise_end)
    }

    /// Mark all remaining pieces of an append as uncertain.
    pub(super) fn mark_dirty(&mut self, id: u64) {
        for segment in self.inventory.iter_mut().filter(|segment| segment.id == id) {
            segment.mark_dirty();
        }
    }

    /// Remove entries for media appends cancelled before they could run.
    pub(super) fn discard_pending(&mut self, ids: &[u64]) {
        self.inventory
            .retain(|segment| segment.validated || !ids.contains(&segment.id));
    }

    // TODO: Describe every remaining part of a chunk when reported ranges contain a hole, instead
    // of choosing one range below. Keep synchronization about current coverage; deciding whether
    // missing data warrants a reload belongs to SegmentLoadingHistory.
    // TODO: Wait for more than one observation before shrinking or removing a chunk, or let
    // chunks grow back? Buffered ranges may take a while to show pushed media.
    pub(super) fn synchronize(&mut self, buffered: &JsTimeRanges, media_offset: f64) {
        let mut segment_idx = 0;
        if segment_idx >= self.inventory.len() {
            return;
        }
        let mut updates: Vec<PendingBufferedChunkModificationTask> = vec![];
        buffered.into_iter().enumerate().for_each(
            |(range_index, (media_range_start, media_range_end))| {
                let range_start = media_range_start - media_offset;
                let range_end = media_range_end - media_offset;
                let mut curr_seg = if let Some(seg) = self.inventory.get(segment_idx) {
                    seg
                } else {
                    return;
                };
                while !curr_seg.validated {
                    segment_idx += 1;
                    curr_seg = if let Some(seg) = self.inventory.get(segment_idx) {
                        seg
                    } else {
                        return;
                    };
                }

                if range_end <= curr_seg.last_buffered_start {
                    // That range is before the current segment
                    // Go to the next range directly
                    return;
                }

                // Remove all segments that are actually before that range
                while range_start >= curr_seg.last_buffered_end || !curr_seg.validated {
                    if curr_seg.validated {
                        log_info!(
                            "SI: {} segment has been completely GCed (s:{}, e:{}, rs:{})",
                            self.media_type,
                            curr_seg.start,
                            curr_seg.end,
                            range_start,
                        );
                        updates.push(PendingBufferedChunkModificationTask::Removal(segment_idx));
                    }
                    segment_idx += 1;
                    curr_seg = if let Some(seg) = self.inventory.get(segment_idx) {
                        seg
                    } else {
                        return;
                    };
                }
                if range_end <= curr_seg.last_buffered_start {
                    // That range is before the current segment
                    return;
                }

                // Here at last, we're sure to be the first chronological validated segment in that
                // range
                if range_start > curr_seg.last_buffered_start {
                    // The range starts after the expected first segment of that range, it has been
                    // GCed at least partially

                    if range_end < curr_seg.last_buffered_end {
                        // The range also ends inside buffer allocated for `curr_seg`
                        // Check that the next range is not more appriopriate to classify the
                        // current segment
                        let next_range_start = buffered.start(range_index + 1);
                        if let Some(next_range_start) = next_range_start {
                            let next_range_start = next_range_start - media_offset;
                            if range_end - f64::max(curr_seg.start, range_start)
                                < next_range_start - curr_seg.end
                            {
                                // There is a high risk that one of the following range is more adapted
                                // here, go to next range
                                return;
                            }
                        }
                    }

                    // Check unnecessary normally but let's repeat it to better indicate intent
                    if curr_seg.validated {
                        log_info!(
                            "SI: {} segment has been partially GCed at the start (pbs:{}, nbs:{})",
                            self.media_type,
                            curr_seg.last_buffered_start,
                            range_start,
                        );
                        updates.push(PendingBufferedChunkModificationTask::UpdateStart {
                            index: segment_idx,
                            start: range_start,
                        });
                    }
                }

                while range_end >= curr_seg.last_buffered_end || !curr_seg.validated {
                    segment_idx += 1;
                    curr_seg = if let Some(seg) = self.inventory.get(segment_idx) {
                        seg
                    } else {
                        return;
                    };
                }

                if range_end > curr_seg.last_buffered_start {
                    // The range finishes inside the current segment

                    // Check (again) that the next range is not more appriopriate to classify the
                    // current segment
                    let next_range_start = buffered.start(range_index + 1);
                    if let Some(next_range_start) = next_range_start {
                        let next_range_start = next_range_start - media_offset;
                        if range_end - f64::max(curr_seg.start, range_start)
                            < next_range_start - curr_seg.end
                        {
                            return;
                        }
                    }

                    // Check unnecessary normally but let's repeat it to better indicate intent
                    if curr_seg.validated {
                        log_info!(
                            "SI: {} segment has been partially GCed at the end (pbe:{}, nbe:{})",
                            self.media_type,
                            curr_seg.last_buffered_end,
                            range_end,
                        );
                        updates.push(PendingBufferedChunkModificationTask::UpdateEnd {
                            index: segment_idx,
                            end: range_end,
                        });
                    }
                    segment_idx += 1;
                }
            },
        );

        if segment_idx < self.inventory.len() {
            log_info!(
                "SI: Multiple {} segments have been completely removed at the end (pl:{}, nl:{})",
                self.media_type,
                self.inventory.len(),
                segment_idx,
            );
            self.inventory.truncate(segment_idx);
        }
        self.process_pending_updates(updates);
        self.clean_up();
    }

    /// Remove segments which became too small from the `SegmentInventory`.
    fn clean_up(&mut self) {
        let mut updates: Vec<PendingBufferedChunkModificationTask> = vec![];
        self.inventory
            .iter()
            .enumerate()
            .for_each(|(seg_idx, seg)| {
                if seg.last_buffered_end() - seg.last_buffered_start() < 0.01 {
                    log_debug!(
                        "SI: {} segment became too small removing (s:{}, e:{}, bs:{}, be:{})",
                        self.media_type,
                        seg.start,
                        seg.end,
                        seg.last_buffered_start(),
                        seg.last_buffered_end(),
                    );
                    updates.push(PendingBufferedChunkModificationTask::Removal(seg_idx));
                }
            });
        self.process_pending_updates(updates);
    }

    fn process_pending_updates(&mut self, mut updates: Vec<PendingBufferedChunkModificationTask>) {
        while let Some(update) = updates.pop() {
            match update {
                PendingBufferedChunkModificationTask::Removal(idx) => {
                    self.inventory.remove(idx);
                }
                PendingBufferedChunkModificationTask::UpdateStart { index, start } => {
                    if let Some(seg) = self.inventory.get_mut(index) {
                        seg.last_buffered_start = start;
                        seg.precise_start = None;
                        seg.precise_end = None;
                    } else {
                        log_error!("SI: unfound index when updating start");
                    }
                }
                PendingBufferedChunkModificationTask::UpdateEnd { index, end } => {
                    if let Some(seg) = self.inventory.get_mut(index) {
                        seg.last_buffered_end = end;
                        seg.precise_start = None;
                        seg.precise_end = None;
                    } else {
                        log_error!("SI: unfound index when updating end");
                    }
                }
            }
        }
    }
}

/// Returns `true` if the buffered start of the given chunk looks coherent enough
/// relatively to what was announced for it
fn start_correction_looks_coherent(seg: &BufferedChunk, start_correction: f64) -> bool {
    let playlist_duration = seg.playlist_end - seg.playlist_start;
    let actual_curr_duration = seg.end - (seg.start + start_correction);
    let diff = f64::abs(actual_curr_duration - playlist_duration);
    diff <= f64::min(0.4, playlist_duration / 3.)
}

/// Returns `true` if the buffered end of the given chunk looks coherent enough
/// relatively to what was announced for it
fn end_correction_looks_coherent(seg: &BufferedChunk, end_correction: f64) -> bool {
    let playlist_duration = seg.playlist_end - seg.playlist_start;
    let actual_curr_duration = (seg.end + end_correction) - seg.start;
    let diff = f64::abs(actual_curr_duration - playlist_duration);
    diff <= f64::min(0.4, playlist_duration / 3.)
}

/// Evaluate the given buffered Chunk's buffered start from its range's start,
/// considering that this chunk is the first one in it.
fn guess_start_correction_from_range_start(
    first_seg_in_range: &BufferedChunk,
    range_start: f64,
    media_type: MediaType,
) -> f64 {
    if first_seg_in_range.start - range_start <= 0.4 {
        let start_correction = range_start - first_seg_in_range.start;
        if start_correction_looks_coherent(first_seg_in_range, start_correction) {
            start_correction
        } else {
            0.
        }
    } else if range_start < first_seg_in_range.start {
        log_debug!(
            "SI: {} range start too far from expected start (r:{}, e:{})",
            media_type,
            range_start,
            first_seg_in_range.start,
        );
        0.
    } else {
        log_debug!(
            "SI: {} segment appears immediately garbage collected at the start (r:{}, e:{})",
            media_type,
            range_start,
            first_seg_in_range.start,
        );
        range_start
    }
}

/// Evaluate the given buffered Chunk's buffered end from its range's end,
/// considering that this chunk is the last one in it.
fn guess_end_correction_from_range_end(
    last_segment_in_range: &BufferedChunk,
    range_end: f64,
    media_type: MediaType,
) -> f64 {
    if range_end - last_segment_in_range.end <= 0.4 {
        let end_correction = range_end - last_segment_in_range.end;
        if end_correction_looks_coherent(last_segment_in_range, end_correction) {
            end_correction
        } else {
            log_debug!(
                "SI: Unreliable {} buffered end correction (r:{}, e:{}, c:{})",
                media_type,
                range_end,
                last_segment_in_range.end,
                end_correction,
            );
            0.
        }
    } else if range_end > last_segment_in_range.end {
        log_debug!(
            "SI: {} range end too far from expected end (r:{}, e:{})",
            media_type,
            range_end,
            last_segment_in_range.end,
        );
        0.
    } else {
        log_debug!(
            "SI: {} segment appears immediately garbage collected at the end (r:{}, e:{})",
            media_type,
            range_end,
            last_segment_in_range.end,
        );
        range_end - last_segment_in_range.end
    }
}

enum PendingBufferedChunkModificationTask {
    UpdateStart { index: usize, start: f64 },
    UpdateEnd { index: usize, end: f64 },
    Removal(usize),
}

enum PendingBufferChunkInsertionTask {
    Insert(usize),
    Replace(usize),
    InsertInside {
        index: usize,
        split_1_end: f64,
        split_2_start: f64,
    },
}

fn check_next_overlapping_segments(
    start: f64,
    end: f64,
    base_idx: usize,
    inventory: &[BufferedChunk],
    media_type: MediaType,
) -> Vec<PendingBufferedChunkModificationTask> {
    let mut updates = vec![];
    let mut new_idx = base_idx;
    while new_idx < inventory.len() {
        let next_seg = inventory.get(new_idx);
        if next_seg.is_none() {
            break;
        }
        let next_seg = next_seg.unwrap();
        if next_seg.start >= end {
            break;
        }
        if next_seg.end > end {
            // The next segment ends after new_segment.
            // Mutate the next segment.
            //
            // Case 1:
            //   base_seg      : |------|
            //   new_segment   :        |======|
            //   next_seg      :            |----|
            //   ===>          : |------|======|-|
            log_debug!(
                "SI: {} segment pushed updates the start of the next one (e:{}, ns: {})",
                media_type,
                end,
                next_seg.start,
            );
            updates.push(PendingBufferedChunkModificationTask::UpdateStart {
                index: new_idx,
                start: next_seg.end,
            });
        } else {
            // The next segment was completely contained in new_segment.
            // Remove it.
            //
            // Case 1:
            //   base_seg      : |------|
            //   new_segment   :        |======|
            //   next_seg      :          |---|
            //   ===>          : |------|======|
            //
            // Case 2:
            //   base_seg      : |------|
            //   new_segment   :        |======|
            //   next_seg      :          |----|
            //   ===>          : |------|======|
            log_debug!(
                "SI: {} segment pushed removes the next one (s:{}, e:{}, ns:{}, ne: {})",
                media_type,
                start,
                end,
                next_seg.start,
                next_seg.end,
            );
            updates.push(PendingBufferedChunkModificationTask::Removal(new_idx));
        }
        new_idx += 1;
    }
    updates
}

#[derive(Clone, Debug)]
pub(super) struct BufferedSegmentMetadata {
    pub(super) playlist_start: f64,

    pub(super) playlist_end: f64,

    pub(super) discontinuity_sequence: u32,

    /// Supposed start, in seconds, the segment is expected to start at.
    pub(super) start: f64,

    /// Supposed end, in seconds, the segment is expected to end at
    pub(super) end: f64,

    pub(super) context: SegmentQualityContext,
}

fn buffered_overlap_size(seg: &BufferedChunk, range: (f64, f64), media_offset: f64) -> f64 {
    let overlap_start = f64::max(seg.start, range.0 - media_offset);
    let overlap_end = f64::min(seg.end, range.1 - media_offset);
    overlap_end - overlap_start
}

fn matches_discontinuity(seg: &BufferedChunk, discontinuity_sequence: u32) -> bool {
    seg.discontinuity_sequence() == discontinuity_sequence
}

#[cfg(test)]
mod tests {
    use super::{BufferedChunk, BufferedSegmentMetadata, SegmentInventory, SegmentQualityContext};
    use crate::{
        bindings::JsTimeRanges,
        bindings::{MediaType, TimescaledTimestamp},
        parser::MediaPlaylistPermanentId,
    };

    fn metadata(start: f64, end: f64) -> BufferedSegmentMetadata {
        metadata_with_discontinuity(start, end, 0)
    }

    fn metadata_with_discontinuity(
        start: f64,
        end: f64,
        discontinuity_sequence: u32,
    ) -> BufferedSegmentMetadata {
        BufferedSegmentMetadata {
            playlist_start: start,
            playlist_end: end,
            discontinuity_sequence,
            start,
            end,
            context: SegmentQualityContext::new(1.0, MediaPlaylistPermanentId::new_for_test(1)),
        }
    }

    #[test]
    fn an_empty_report_can_remove_pending_entries_before_their_results() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let id = inventory.insert_segment(metadata(10., 12.));
        inventory.insert_segment(metadata(12., 14.));
        inventory.synchronize(&JsTimeRanges::new(vec![]), 0.);
        assert!(inventory.inventory().is_empty());
        inventory.reconcile_push_result(id, &JsTimeRanges::new(vec![10., 12.]), 0., true);
        assert!(inventory.inventory().is_empty());
    }

    #[test]
    fn cancellation_keeps_other_entries_and_reconciles_the_failed_append() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let earlier = inventory.insert_segment(metadata(0., 4.));
        inventory.reconcile_push_result(earlier, &JsTimeRanges::new(vec![0., 4.]), 0., true);
        let failed = inventory.insert_segment(metadata(4., 8.));
        let cancelled = inventory.insert_segment(metadata(8., 12.));
        let other = inventory.insert_segment(metadata(12., 16.));

        inventory.discard_pending(&[cancelled, earlier]);
        assert_eq!(
            inventory
                .inventory()
                .iter()
                .map(|segment| segment.id)
                .collect::<Vec<_>>(),
            vec![earlier, failed, other]
        );
        inventory.reconcile_push_result(failed, &JsTimeRanges::new(vec![0., 6.]), 0., false);
        let failed_entry = inventory
            .inventory()
            .iter()
            .find(|segment| segment.id == failed)
            .unwrap();
        assert!(failed_entry.validated);
        assert_eq!(failed_entry.last_buffered_end(), 6.);
        // The unlisted entry survived cancellation above, but normal buffer
        // synchronization can still remove it when its data is absent.
        assert!(!inventory
            .inventory()
            .iter()
            .any(|segment| segment.id == other));
    }

    #[test]
    fn failed_append_keeps_partial_data_dirty_until_replaced() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let previous = inventory.insert_segment(metadata(150., 160.));
        inventory.reconcile_push_result(previous, &JsTimeRanges::new(vec![150., 160.]), 0., true);
        let id = inventory.insert_segment(metadata(160., 170.));
        let ranges = JsTimeRanges::new(vec![150., 160., 167.751, 170.]);
        inventory.reconcile_push_result(id, &ranges, 0., false);
        inventory.mark_dirty(id);
        inventory.synchronize(&ranges, 0.);
        let chunk = inventory
            .inventory()
            .iter()
            .find(|chunk| chunk.id == id)
            .unwrap();
        assert_eq!(chunk.playlist_start(), 160.);
        assert_eq!(chunk.last_buffered_start(), 167.751);
        assert_eq!(chunk.last_buffered_end(), 170.);
        assert!(chunk.is_dirty());
        assert!(!chunk.covers_range(160., 170., 0.5));
        assert!(chunk.covers_range(167.751, 170., 0.));

        let retry = inventory.insert_segment(metadata(160., 170.));
        inventory.reconcile_push_result(retry, &ranges, 0., true);
        assert!(inventory.inventory().iter().all(|chunk| !chunk.is_dirty()));
    }

    #[test]
    fn splitting_a_dirty_entry_keeps_both_old_pieces_dirty() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let id = inventory.insert_segment(metadata(0., 12.));
        inventory.reconcile_push_result(id, &JsTimeRanges::new(vec![0., 12.]), 0., true);
        inventory.mark_dirty(id);
        inventory.insert_segment(metadata(4., 8.));
        assert_eq!(inventory.inventory().len(), 3);
        let dirty: Vec<_> = inventory
            .inventory()
            .iter()
            .map(|chunk| chunk.is_dirty())
            .collect();
        assert_eq!(dirty, vec![true, false, true]);
    }

    #[test]
    fn timing_anchor_prefers_precise_start_on_current_overlapping_segment() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let seg_id = inventory.insert_segment(metadata(10.0, 20.0));
        inventory.update_precise_timing(
            seg_id,
            Some(TimescaledTimestamp::new(900_000, 90_000)), // 10
            Some(TimescaledTimestamp::new(1_800_000, 90_000)), // 20
        );

        let anchor = inventory
            .infer_probable_base_dts(10.0, 20.0, 0)
            .expect("expected overlap anchor");
        assert_eq!(anchor.value(), 900_000);
        assert_eq!(anchor.timescale(), 90_000);
    }

    #[test]
    fn timing_anchor_prefers_overlapping_precise_start_over_previous_end() {
        let mut inventory = SegmentInventory::new(MediaType::Video);

        let prev_id = inventory.insert_segment(metadata(0.0, 10.0));
        inventory.update_precise_timing(
            prev_id,
            Some(TimescaledTimestamp::new(0, 90_000)), // 0
            Some(TimescaledTimestamp::new(900_000, 90_000)), // 90
        );

        let overlap_id = inventory.insert_segment(metadata(10.0, 20.0));
        inventory.update_precise_timing(
            overlap_id,
            Some(TimescaledTimestamp::new(950_000, 90_000)), // 10.5555555...
            Some(TimescaledTimestamp::new(1_850_000, 90_000)), // 20.555555...
        );

        let anchor = inventory
            .infer_probable_base_dts(10.0, 20.0, 0)
            .expect("expected overlap anchor");
        assert_eq!(anchor.value(), 950_000);
        assert_eq!(anchor.timescale(), 90_000);
    }

    #[test]
    fn timing_anchor_falls_back_to_previous_precise_end_without_overlap() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let prev_id = inventory.insert_segment(metadata(0.0, 10.0));
        inventory.update_precise_timing(
            prev_id,
            Some(TimescaledTimestamp::new(0, 90_000)), // 0
            Some(TimescaledTimestamp::new(900_000, 90_000)), // 10
        );

        let anchor = inventory
            .infer_probable_base_dts(10.0, 20.0, 0)
            .expect("expected previous end anchor");
        assert_eq!(anchor.value(), 900_000);
        assert_eq!(anchor.timescale(), 90_000);
    }

    #[test]
    fn timing_anchor_don_t_include_different_timing() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let prev_id = inventory.insert_segment(metadata(3.0, 13.0));
        inventory.update_precise_timing(
            prev_id,
            Some(TimescaledTimestamp::new(270_000, 90_000)), // 3
            Some(TimescaledTimestamp::new(1_170_000, 90_000)), // 13
        );

        let anchor = inventory.infer_probable_base_dts(10.0, 20.0, 0);
        assert!(anchor.is_none());
    }

    #[test]
    fn timing_anchor_should_have_tolerance() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let prev_id = inventory.insert_segment(metadata(10.01, 20.01));
        inventory.update_precise_timing(
            prev_id,
            Some(TimescaledTimestamp::new(900_900, 90_000)), // 10.01
            Some(TimescaledTimestamp::new(1_800_900, 90_000)), // 20.01
        );

        let anchor = inventory
            .infer_probable_base_dts(10.0, 20.0, 0)
            .expect("expected overlap anchor");
        assert_eq!(anchor.value(), 900_900);
        assert_eq!(anchor.timescale(), 90_000);
    }

    #[test]
    fn timing_anchor_ignores_different_discontinuity_sequence() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let seg_id = inventory.insert_segment(metadata_with_discontinuity(10.0, 20.0, 7));
        inventory.update_precise_timing(
            seg_id,
            Some(TimescaledTimestamp::new(900_000, 90_000)),
            Some(TimescaledTimestamp::new(1_800_000, 90_000)),
        );

        let anchor = inventory.infer_probable_base_dts(10.0, 20.0, 8);
        assert!(anchor.is_none());
    }

    #[test]
    fn timing_anchor_accepts_matching_discontinuity_sequence() {
        let mut inventory = SegmentInventory::new(MediaType::Video);
        let seg_id = inventory.insert_segment(metadata_with_discontinuity(10.0, 20.0, 7));
        inventory.update_precise_timing(
            seg_id,
            Some(TimescaledTimestamp::new(900_000, 90_000)),
            Some(TimescaledTimestamp::new(1_800_000, 90_000)),
        );

        let anchor = inventory
            .infer_probable_base_dts(10.0, 20.0, 7)
            .expect("expected discontinuity-matched overlap anchor");
        assert_eq!(anchor.value(), 900_000);
        assert_eq!(anchor.timescale(), 90_000);
    }

    #[test]
    fn coverage_query_uses_requested_range_and_caller_tolerance() {
        let mut chunk = BufferedChunk::new(metadata(8., 12.), 1);
        chunk.last_buffered_start = 8.5;
        chunk.last_buffered_end = 11.5;
        assert!(chunk.covers_range(8., 12., 0.5));
        assert!(!chunk.covers_range(8., 12., 0.49));
        assert!(chunk.covers_range(8.5, 11.5, 0.));
        assert!(chunk.covers_range(9., 10., 0.));
        assert!(!chunk.covers_range(8., 10., 0.));
        assert!(!chunk.covers_range(9., 12., 0.));
        chunk.mark_dirty();
        assert!(chunk.covers_range(9., 10., 0.));
    }

    #[test]
    fn absent_coverage_does_not_cover_a_small_nonempty_request() {
        let mut chunk = BufferedChunk::new(metadata(8., 12.), 1);
        chunk.last_buffered_start = 10.;
        chunk.last_buffered_end = 10.;
        assert!(!chunk.covers_range(9.75, 10.25, 0.5));
        assert!(chunk.covers_range(10., 10., 0.));
    }
}
