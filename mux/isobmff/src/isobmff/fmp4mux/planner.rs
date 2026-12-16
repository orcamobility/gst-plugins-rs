// Copyright (C) 2026 Nirbheek Chauhan
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! Single-threaded, sans-IO scheduling core for `fmp4mux`.
//!
//! Owns the production GOP queue metadata, readiness evaluation, fragment/chunk/manual
//! boundary planning, header-change epoch draining, and GOP slicing across all scheduling
//! policies (`Manual`, `DurationChunk`, `KeyframeChunk`, `FragmentOnly`).
//!
//! Parameterized over the sample payload type `P: SampleLike` so `imp.rs` passes
//! `GopBuffer` directly (zero snapshot cloning) while unit tests and the randomized
//! fuzzer drive the exact same production state machine single-threaded without
//! GStreamer threads or pads.

use std::collections::VecDeque;

/// Manual split marker attached to a sample or pending on a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SplitKind {
    Chunk,
    Fragment,
}

/// Scheduling policy unifying all `fmp4mux` fragmentation and chunking modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Manual,
    DurationChunk {
        fragment_duration_ns: u64,
        chunk_duration_ns: u64,
    },
    KeyframeChunk {
        fragment_duration_ns: u64,
    },
    FragmentOnly {
        fragment_duration_ns: u64,
    },
}

impl Policy {
    pub(crate) fn is_chunk_mode(self) -> bool {
        matches!(
            self,
            Policy::DurationChunk { .. } | Policy::KeyframeChunk { .. }
        )
    }

    pub(crate) fn is_keyframe_chunk(self) -> bool {
        matches!(self, Policy::KeyframeChunk { .. })
    }

    pub(crate) fn is_manual(self) -> bool {
        matches!(self, Policy::Manual)
    }
}

/// Minimal metadata interface required from a queued sample payload `P`.
pub(crate) trait SampleLike {
    fn pts_ns(&self) -> u64;
    fn pts_position_ns(&self) -> u64 {
        self.pts_ns()
    }
    fn dts_ns(&self) -> Option<i128>;
    fn is_delta(&self) -> bool;
    fn is_gap(&self) -> bool;
    fn split_markers(&self) -> &[SplitKind];
    fn split_markers_mut(&mut self) -> &mut Vec<SplitKind>;
}

/// A queued GOP (or partial GOP tail after chunk splitting).
#[derive(Debug)]
pub(crate) struct ScheduledGop<P> {
    pub(crate) start_pts_ns: u64,
    pub(crate) start_dts_ns: Option<i128>,
    pub(crate) earliest_pts_ns: u64,
    pub(crate) earliest_pts_position_ns: u64,
    pub(crate) final_earliest_pts: bool,
    pub(crate) end_pts_ns: u64,
    pub(crate) final_end_pts: bool,
    pub(crate) end_dts_ns: Option<i128>,
    pub(crate) buffers: Vec<P>,
}

/// Per-track scheduling state owned by the core (embedded directly in `imp::Stream`).
#[derive(Debug)]
pub(crate) struct TrackState<P> {
    /// Queued GOPs in newest-first order (`front` = newest, `back` = oldest).
    pub(crate) gops: VecDeque<ScheduledGop<P>>,
    pub(crate) pending_split_now: Vec<SplitKind>,
    pub(crate) intra_only: bool,
    #[allow(dead_code)]
    pub(crate) requires_dts: bool,
    pub(crate) is_eos: bool,
    pub(crate) caps_or_tag_change: bool,
    pub(crate) pushed_incomplete_gop: bool,
    pub(crate) fragment_filled: bool,
    pub(crate) chunk_filled: bool,
    pub(crate) late_gop: bool,
}

impl<P> TrackState<P> {
    pub(crate) fn new(intra_only: bool, requires_dts: bool) -> Self {
        Self {
            gops: VecDeque::new(),
            pending_split_now: Vec::new(),
            intra_only,
            requires_dts,
            is_eos: false,
            caps_or_tag_change: false,
            pushed_incomplete_gop: false,
            fragment_filled: false,
            chunk_filled: false,
            late_gop: false,
        }
    }

    pub(crate) fn clear_readiness(&mut self) {
        self.fragment_filled = false;
        self.chunk_filled = false;
        self.late_gop = false;
    }

    pub(crate) fn manual_marker_count(&self) -> usize
    where
        P: SampleLike,
    {
        self.pending_split_now.len()
            + self
                .gops
                .iter()
                .flat_map(|g| g.buffers.iter())
                .map(|b| b.split_markers().len())
                .sum::<usize>()
    }
}

/// Cursor timestamps shared across the scheduling core and adapter.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CursorState {
    pub(crate) fragment_start_pts_ns: Option<u64>,
    pub(crate) fragment_end_pts_ns: Option<u64>,
    pub(crate) chunk_start_pts_ns: Option<u64>,
}

/// Context for one scheduling step.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepContext {
    pub(crate) policy: Policy,
    pub(crate) timeout: bool,
    pub(crate) all_eos: bool,
    pub(crate) need_new_header: bool,
}

/// Per-track slice instruction computed by the planner before mutating queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackDrain {
    None,
    WholeGops {
        count: usize,
        mark_incomplete: bool,
    },
    SplitOldestGop {
        whole_gops_before: usize,
        split_at: usize,
        consume_marker: bool,
    },
    ConsumeLeadingMarkerOnly,
}

/// Outcome of one single-threaded scheduling step.
#[derive(Debug)]
pub(crate) enum StepAction<P> {
    /// Cannot make progress without more samples, EOS, or timeout.
    NeedMoreData,
    /// Nothing left to drain for the current cycle.
    Idle,
    /// Consumed a manual split marker or advanced past an empty/gap window without emitting media.
    AdvanceWithoutMedia {
        next_chunk_start_pts_ns: Option<u64>,
        start_new_fragment: bool,
    },
    /// Emit one chunk/fragment containing the drained GOPs per track.
    Emit {
        drained: Vec<Vec<ScheduledGop<P>>>,
        chunk_end_pts_ns: u64,
        fragment_start: bool,
        fragment_filled: bool,
    },
}

/// Enqueue one normalized sample into `track`, updating GOP bounds and finality.
///
/// Returns `false` if a leading delta frame arrived with no open GOP (caller should drop it).
#[allow(dead_code)]
pub(crate) fn enqueue_sample<P: SampleLike>(
    track: &mut TrackState<P>,
    mut sample: P,
    end_pts_ns: u64,
    end_dts_ns: Option<i128>,
) -> bool {
    let pts = sample.pts_ns();
    let dts = sample.dts_ns();
    let is_delta = sample.is_delta();
    let is_gap = sample.is_gap();

    let starts_new_gop = track.intra_only
        || !is_delta
        || (is_gap && track.gops.is_empty())
        || (track.gops.is_empty() && track.pushed_incomplete_gop);

    if starts_new_gop {
        if !is_delta && !is_gap {
            track.pushed_incomplete_gop = false;
        }
        sample
            .split_markers_mut()
            .extend(track.pending_split_now.drain(..));

        let gop = ScheduledGop {
            start_pts_ns: pts,
            start_dts_ns: dts,
            earliest_pts_ns: pts,
            earliest_pts_position_ns: sample.pts_position_ns(),
            final_earliest_pts: !track.requires_dts || is_gap,
            end_pts_ns,
            final_end_pts: track.intra_only,
            end_dts_ns,
            buffers: vec![sample],
        };
        track.gops.push_front(gop);

        if let Some(prev_gop) = track.gops.get_mut(1) {
            // Preserve max observed PTS in prev_gop while capping inflated declared duration
            // at the next GOP's start (F10).
            prev_gop.end_pts_ns = prev_gop
                .buffers
                .iter()
                .map(|b| b.pts_ns())
                .max()
                .map_or(pts, |max_pts| max_pts.max(pts));
            prev_gop.end_dts_ns = match (dts, prev_gop.buffers.last().and_then(|b| b.dts_ns())) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            if !track.requires_dts {
                prev_gop.final_end_pts = true;
            }
            if !prev_gop.final_earliest_pts {
                prev_gop.final_earliest_pts = true;
                if let Some(prev_prev_gop) = track.gops.get_mut(2) {
                    prev_prev_gop.final_end_pts = true;
                }
            }
        }
        true
    } else if let Some(gop) = track.gops.front_mut() {
        sample
            .split_markers_mut()
            .extend(track.pending_split_now.drain(..));
        gop.end_pts_ns = gop.end_pts_ns.max(end_pts_ns);
        gop.end_dts_ns = match (gop.end_dts_ns, end_dts_ns) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        gop.buffers.push(sample);

        if track.requires_dts {
            let dts_val = dts.expect("DTS required");
            if gop.earliest_pts_ns > pts && !gop.final_earliest_pts {
                gop.earliest_pts_ns = pts;
                gop.earliest_pts_position_ns = gop.buffers.last().unwrap().pts_position_ns();
                if let Some(prev_gop) = track.gops.get_mut(1) {
                    prev_gop.end_pts_ns = prev_gop
                        .buffers
                        .iter()
                        .map(|b| b.pts_ns())
                        .max()
                        .map_or(pts, |max_pts| max_pts.max(pts));
                }
            }

            let gop = track.gops.front_mut().unwrap();
            if dts_val >= gop.start_pts_ns as i128 && !gop.final_earliest_pts {
                gop.final_earliest_pts = true;
                if let Some(prev_gop) = track.gops.get_mut(1) {
                    prev_gop.final_end_pts = true;
                }
            }
        }
        true
    } else {
        false
    }
}

/// Compute initial earliest PTS across tracks. Individually-EOS tracks with no queued GOPs
/// do not block startup (§1.12).
#[allow(dead_code)]
pub(crate) fn compute_earliest_pts<P>(
    tracks: &[TrackState<P>],
    timeout: bool,
    all_eos: bool,
    need_new_header: bool,
) -> Option<u64> {
    let mut earliest: Option<u64> = None;
    for track in tracks {
        if let Some(gop) = track.gops.back() {
            if !gop.final_earliest_pts && !track.is_eos && !timeout && !all_eos && !need_new_header
            {
                return None;
            }
            earliest = Some(earliest.map_or(gop.earliest_pts_ns, |e| e.min(gop.earliest_pts_ns)));
        } else if !track.is_eos && !timeout && !all_eos && !need_new_header {
            return None;
        }
    }
    earliest
}

/// Recompute readiness flags for a single track from scratch (no sticky `|=` drift).
pub(crate) fn refresh_readiness<P: SampleLike>(
    policy: Policy,
    track: &mut TrackState<P>,
    cursor: &CursorState,
) {
    track.clear_readiness();

    if track.caps_or_tag_change {
        track.fragment_filled = true;
        return;
    }

    match policy {
        Policy::Manual => {
            let split = track
                .gops
                .iter()
                .rev()
                .flat_map(|g| g.buffers.iter())
                .flat_map(|b| b.split_markers().iter().copied())
                .next()
                .or_else(|| {
                    if track.gops.is_empty() {
                        track.pending_split_now.first().copied()
                    } else {
                        None
                    }
                });
            if let Some(split) = split {
                match split {
                    SplitKind::Fragment => track.fragment_filled = true,
                    SplitKind::Chunk => track.chunk_filled = true,
                }
            }
        }
        Policy::DurationChunk {
            chunk_duration_ns, ..
        } => {
            let (Some(fragment_end), Some(chunk_start)) =
                (cursor.fragment_end_pts_ns, cursor.chunk_start_pts_ns)
            else {
                return;
            };
            let chunk_end = chunk_start.saturating_add(chunk_duration_ns);

            if let Some(oldest) = track.gops.back() {
                if (oldest.final_end_pts || track.is_eos)
                    && oldest.end_pts_ns >= fragment_end
                    && (oldest.end_pts_ns <= fragment_end
                        || oldest
                            .buffers
                            .last()
                            .is_some_and(|b| b.pts_ns() < chunk_end))
                {
                    track.fragment_filled = true;
                }
                if oldest.earliest_pts_ns >= fragment_end
                    && !oldest.buffers.first().is_some_and(|b| b.is_delta())
                {
                    track.fragment_filled = true;
                    track.late_gop = true;
                }
            }

            if !track.fragment_filled {
                // Any finalized GOP stretching past fragment_end whose last sample starts inside this chunk,
                // OR an older GOP ending before fragment_end followed by a GOP that reaches/straddles fragment_end.
                let straddling_next = track.gops.len() >= 2
                    && track.gops.back().is_some_and(|o| {
                        (o.final_end_pts || track.is_eos)
                            && o.end_pts_ns < fragment_end
                            && o.end_pts_ns <= chunk_end
                    })
                    && track.gops.get(track.gops.len() - 2).is_some_and(|next| {
                        next.end_pts_ns > fragment_end && !next.buffers.iter().all(|b| b.is_gap())
                    });
                if straddling_next
                    || track.gops.iter().any(|gop| {
                        (gop.final_end_pts || track.is_eos)
                            && gop.end_pts_ns >= fragment_end
                            && gop.buffers.last().is_some_and(|b| b.pts_ns() < chunk_end)
                    })
                {
                    track.fragment_filled = true;
                }
            }

            if !track.fragment_filled {
                if let Some(latest_final) = track
                    .gops
                    .iter()
                    .find(|g| g.final_earliest_pts || track.is_eos)
                {
                    let reaches_chunk = ((latest_final.final_end_pts || track.is_eos)
                        && latest_final.end_pts_ns >= chunk_end)
                        || latest_final.earliest_pts_ns >= chunk_end
                        || latest_final
                            .buffers
                            .last()
                            .is_some_and(|b| b.pts_ns() >= chunk_end)
                        || (latest_final.buffers.len() == 1
                            && latest_final.end_pts_ns >= chunk_end);
                    if reaches_chunk {
                        track.chunk_filled = true;
                    }
                    if chunk_end >= fragment_end
                        && latest_final.earliest_pts_ns >= fragment_end
                        && !latest_final.buffers.first().is_some_and(|b| b.is_delta())
                        && track
                            .gops
                            .back()
                            .is_some_and(|oldest| oldest.end_pts_ns <= fragment_end)
                    {
                        track.fragment_filled = true;
                    }
                }
            }
        }
        Policy::KeyframeChunk { .. } | Policy::FragmentOnly { .. } => {
            let Some(fragment_end) = cursor.fragment_end_pts_ns else {
                return;
            };
            if let Some(oldest) = track.gops.back() {
                if oldest.start_pts_ns >= fragment_end {
                    track.fragment_filled = true;
                    track.late_gop = true;
                    return;
                }
            }
            if let Some(latest_final) = track.gops.iter().find(|g| g.final_end_pts || track.is_eos)
            {
                if latest_final.end_pts_ns >= fragment_end {
                    track.fragment_filled = true;
                }
            }
            if policy.is_keyframe_chunk()
                && !track.fragment_filled
                && track
                    .gops
                    .back()
                    .is_some_and(|g| g.final_end_pts || track.is_eos)
            {
                track.chunk_filled = true;
            }
        }
    }
}

/// Find the authoritative reference track for duration-chunked or fragment/keyframe mode.
fn select_reference_track<P: SampleLike>(
    policy: Policy,
    tracks: &[TrackState<P>],
    fragment_end_pts_ns: u64,
    all_eos: bool,
) -> Option<usize> {
    tracks.iter().enumerate().find_map(|(idx, t)| {
        let eligible = (!t.is_eos || !t.gops.is_empty() || all_eos)
            && t.gops.back().is_some_and(|gop| {
                if policy.is_chunk_mode() {
                    gop.earliest_pts_ns <= fragment_end_pts_ns
                        || gop.start_pts_ns <= fragment_end_pts_ns
                        || gop.buffers.first().is_some_and(|b| b.is_delta())
                } else {
                    gop.start_pts_ns < fragment_end_pts_ns
                }
            });
        eligible.then_some(idx)
    })
}

/// Compute slice instruction for one track in `Policy::Manual`.
fn plan_manual_track<P: SampleLike>(
    track: &TrackState<P>,
    all_eos: bool,
    need_new_header: bool,
) -> TrackDrain {
    if track.gops.is_empty() {
        return TrackDrain::None;
    }
    if !track.fragment_filled && !track.chunk_filled && !all_eos && !need_new_header {
        return TrackDrain::None;
    }

    let mut whole_gops = 0usize;
    for gop in track.gops.iter().rev() {
        if let Some(split_idx) = gop
            .buffers
            .iter()
            .position(|b| !b.split_markers().is_empty())
        {
            if split_idx == 0 {
                if whole_gops == 0 {
                    return TrackDrain::ConsumeLeadingMarkerOnly;
                }
                return TrackDrain::SplitOldestGop {
                    whole_gops_before: whole_gops,
                    split_at: 0,
                    consume_marker: true,
                };
            }
            return TrackDrain::SplitOldestGop {
                whole_gops_before: whole_gops,
                split_at: split_idx,
                consume_marker: true,
            };
        }
        whole_gops += 1;
    }

    TrackDrain::WholeGops {
        count: whole_gops,
        mark_incomplete: need_new_header
            && track
                .gops
                .front()
                .is_some_and(|g| !g.final_end_pts && !track.is_eos),
    }
}

/// Compute slice instruction for one track in `Policy::DurationChunk`.
#[allow(clippy::too_many_arguments)]
fn plan_duration_chunk_track<P: SampleLike>(
    track: &TrackState<P>,
    is_reference: bool,
    chunk_start_pts_ns: u64,
    chunk_end_pts_ns: Option<u64>,
    fragment_end_pts_ns: u64,
    chunk_duration_ns: u64,
    fragment_filled: bool,
    timeout: bool,
    need_new_header: bool,
) -> Result<TrackDrain, ()> {
    let Some(oldest) = track.gops.back() else {
        return Ok(TrackDrain::None);
    };

    // Defer a late keyframe GOP at/after fragment_end to the next fragment.
    if fragment_filled
        && !need_new_header
        && !track.intra_only
        && oldest.earliest_pts_ns >= fragment_end_pts_ns
        && !oldest.buffers.first().is_some_and(|b| b.is_delta())
    {
        return Ok(TrackDrain::None);
    }

    let dequeue_end = if let Some(ce) = chunk_end_pts_ns {
        ce
    } else if fragment_filled && chunk_start_pts_ns < fragment_end_pts_ns {
        fragment_end_pts_ns
    } else {
        chunk_start_pts_ns.saturating_add(chunk_duration_ns)
    };

    // F2 fix: when draining an old header epoch (`need_new_header`), pads are blocked from
    // admitting new samples until the old epoch drains completely. Drain all queued GOPs
    // (marking incomplete if needed) rather than returning NeedMoreData and deadlocking.
    if need_new_header {
        let mut whole = 0usize;
        for gop in track.gops.iter().rev() {
            if gop.end_pts_ns <= dequeue_end || is_reference || whole == 0 {
                whole += 1;
            } else {
                break;
            }
        }
        let mark_incomplete = whole > 0
            && whole == track.gops.len()
            && track
                .gops
                .front()
                .is_some_and(|g| !g.final_end_pts && !track.is_eos);
        return Ok(TrackDrain::WholeGops {
            count: whole,
            mark_incomplete,
        });
    }

    let mut whole = 0usize;
    for gop in track.gops.iter().rev() {
        let gop_final = gop.final_end_pts || track.is_eos;

        if fragment_filled {
            if gop_final
                && (gop.end_pts_ns <= dequeue_end
                    || (whole == 0 && gop.buffers.iter().all(|b| b.is_gap())))
            {
                whole += 1;
                if gop.end_pts_ns >= fragment_end_pts_ns && !track.intra_only {
                    break;
                }
                continue;
            }
            let chunk_end = chunk_start_pts_ns.saturating_add(chunk_duration_ns);
            if gop_final
                && !track.intra_only
                && gop.end_pts_ns > dequeue_end
                && gop
                    .buffers
                    .last()
                    .is_some_and(|b| b.pts_ns() < dequeue_end.max(chunk_end))
                && whole == 0
            {
                whole += 1;
                break;
            }
            if gop.earliest_pts_ns >= dequeue_end || (!gop.final_earliest_pts && !track.is_eos) {
                break;
            }
            if whole > 0 {
                break;
            }
            if track.intra_only {
                // Intra-only streams can split at any sample boundary <= dequeue_end.
                let split_at = gop
                    .buffers
                    .iter()
                    .position(|b| b.pts_ns() >= dequeue_end)
                    .unwrap_or(gop.buffers.len());
                if split_at == gop.buffers.len() {
                    whole += 1;
                    break;
                } else if split_at > 0 {
                    return Ok(TrackDrain::SplitOldestGop {
                        whole_gops_before: whole,
                        split_at,
                        consume_marker: false,
                    });
                } else {
                    break;
                }
            }
            // Inter-frame track: never split a keyframe GOP on fragment close (F4).
            if !is_reference && !gop.buffers.first().is_some_and(|b| b.is_delta()) {
                break;
            }
            if is_reference {
                return Err(());
            }
            break;
        } else {
            // Normal chunk drain (not closing fragment).
            if gop_final
                && (gop.end_pts_ns <= dequeue_end
                    || (whole == 0 && gop.buffers.iter().all(|b| b.is_gap())))
            {
                whole += 1;
                if gop.end_pts_ns >= fragment_end_pts_ns && !track.intra_only {
                    break;
                }
                continue;
            }
            if gop.earliest_pts_ns >= dequeue_end || (!gop.final_earliest_pts && !track.is_eos) {
                break;
            }
            // Split GOP at chunk boundary using earliest_pts-aware prefix scan.
            let mut split_at = 0usize;
            for (i, b) in gop.buffers.iter().enumerate() {
                if b.pts_ns() < dequeue_end {
                    split_at = i + 1;
                }
            }
            if split_at == 0 && gop.earliest_pts_ns < dequeue_end {
                split_at = 1;
            }
            if split_at >= gop.buffers.len() {
                if gop_final {
                    whole += 1;
                } else if whole == 0
                    && (timeout
                        || (is_reference
                            && gop.buffers.len() == 1
                            && gop.end_pts_ns >= dequeue_end))
                {
                    // Single stretched frame spanning past dequeue_end (or live timeout):
                    // emit available buffers of the open GOP.
                    return Ok(TrackDrain::WholeGops {
                        count: 1,
                        mark_incomplete: true,
                    });
                } else if is_reference && whole == 0 {
                    return Err(());
                }
                break;
            }
            if split_at > 0 {
                return Ok(TrackDrain::SplitOldestGop {
                    whole_gops_before: whole,
                    split_at,
                    consume_marker: false,
                });
            }
            break;
        }
    }

    if whole == 0 {
        Ok(TrackDrain::None)
    } else {
        Ok(TrackDrain::WholeGops {
            count: whole,
            mark_incomplete: false,
        })
    }
}

/// Compute slice instruction for `Policy::FragmentOnly` or `Policy::KeyframeChunk`.
fn plan_whole_gop_track<P: SampleLike>(
    track: &TrackState<P>,
    is_reference: bool,
    dequeue_end_pts_ns: u64,
    is_keyframe_chunk: bool,
    need_new_header: bool,
    drain_all: bool,
) -> Result<TrackDrain, ()> {
    let mut whole = 0usize;
    let mut mark_incomplete = false;
    for gop in track.gops.iter().rev() {
        if !drain_all && gop.start_pts_ns >= dequeue_end_pts_ns {
            break;
        }
        let gop_final = gop.final_end_pts || track.is_eos;
        if !gop_final {
            if !track.pushed_incomplete_gop
                && ((whole == 0 && need_new_header) || track.caps_or_tag_change)
            {
                whole += 1;
                mark_incomplete = true;
            } else if whole == 0 && is_reference {
                return Err(());
            }
            break;
        }
        if !drain_all && gop.end_pts_ns > dequeue_end_pts_ns && (!is_reference || whole > 0) {
            break;
        }
        whole += 1;
        if is_keyframe_chunk {
            break;
        }
    }
    if whole == 0 {
        Ok(TrackDrain::None)
    } else {
        Ok(TrackDrain::WholeGops {
            count: whole,
            mark_incomplete,
        })
    }
}

/// Execute a validated `TrackDrain` on `track`, returning the drained GOPs.
pub(crate) fn apply_track_drain<P: SampleLike>(
    track: &mut TrackState<P>,
    drain: TrackDrain,
    is_manual: bool,
) -> Vec<ScheduledGop<P>> {
    let mut out = Vec::new();
    match drain {
        TrackDrain::None => {}
        TrackDrain::ConsumeLeadingMarkerOnly => {
            if let Some(gop) = track.gops.back_mut() {
                if let Some(first) = gop.buffers.first_mut() {
                    if !first.split_markers().is_empty() {
                        first.split_markers_mut().remove(0);
                    }
                }
            }
        }
        TrackDrain::WholeGops {
            count,
            mark_incomplete,
        } => {
            for _ in 0..count {
                if let Some(gop) = track.gops.pop_back() {
                    out.push(gop);
                }
            }
            if mark_incomplete {
                track.pushed_incomplete_gop = true;
            }
        }
        TrackDrain::SplitOldestGop {
            whole_gops_before,
            split_at,
            consume_marker,
        } => {
            for _ in 0..whole_gops_before {
                if let Some(gop) = track.gops.pop_back() {
                    out.push(gop);
                }
            }
            if let Some(gop) = track.gops.back_mut() {
                if split_at == 0 {
                    if consume_marker
                        && let Some(first) = gop.buffers.first_mut()
                        && !first.split_markers().is_empty()
                    {
                        first.split_markers_mut().remove(0);
                    }
                } else if split_at < gop.buffers.len() {
                    let start_pts_ns = gop.start_pts_ns;
                    let start_dts_ns = gop.start_dts_ns;
                    let earliest_pts_ns = gop.earliest_pts_ns;
                    let earliest_pts_position_ns = gop.earliest_pts_position_ns;

                    let mut prefix = std::mem::take(&mut gop.buffers);
                    gop.buffers = prefix.split_off(split_at);

                    let (rem_earliest, rem_earliest_pos) = gop
                        .buffers
                        .iter()
                        .min_by_key(|b| b.pts_ns())
                        .map(|b| (b.pts_ns(), b.pts_position_ns()))
                        .unwrap_or((gop.buffers[0].pts_ns(), gop.buffers[0].pts_position_ns()));
                    gop.start_pts_ns = gop.buffers[0].pts_ns();
                    gop.start_dts_ns = gop.buffers[0].dts_ns();
                    gop.earliest_pts_ns = rem_earliest;
                    gop.earliest_pts_position_ns = rem_earliest_pos;

                    if consume_marker && !gop.buffers[0].split_markers().is_empty() {
                        gop.buffers[0].split_markers_mut().remove(0);
                    }

                    out.push(ScheduledGop {
                        start_pts_ns,
                        start_dts_ns,
                        earliest_pts_ns,
                        earliest_pts_position_ns,
                        final_earliest_pts: true,
                        end_pts_ns: rem_earliest,
                        final_end_pts: true,
                        end_dts_ns: gop.start_dts_ns,
                        buffers: prefix,
                    });
                }
            }
        }
    }

    if is_manual && track.gops.is_empty() && !track.pending_split_now.is_empty() {
        track.pending_split_now.remove(0);
    }

    out
}

/// Run one single-threaded scheduling step across all tracks.
pub(crate) fn step<P: SampleLike>(
    tracks: &mut [TrackState<P>],
    cursor: &mut CursorState,
    ctx: StepContext,
) -> StepAction<P> {
    if !ctx.all_eos
        && !(ctx.timeout && !ctx.policy.is_manual())
        && !ctx.need_new_header
        && tracks
            .iter()
            .any(|t| !t.chunk_filled && !t.fragment_filled && !t.is_eos)
    {
        return StepAction::Idle;
    }

    let (Some(fragment_start_pts_ns), Some(chunk_start_pts_ns)) =
        (cursor.fragment_start_pts_ns, cursor.chunk_start_pts_ns)
    else {
        return StepAction::Idle;
    };
    let fragment_start = fragment_start_pts_ns == chunk_start_pts_ns;

    let manual_markers_before: usize = if ctx.policy.is_manual() {
        tracks.iter().map(|t| t.manual_marker_count()).sum()
    } else {
        0
    };

    let (reference_track, mut fragment_filled) = match ctx.policy {
        Policy::Manual => (None, tracks.iter().any(|t| t.fragment_filled)),
        Policy::DurationChunk { .. } => {
            let fragment_end = cursor.fragment_end_pts_ns.unwrap();
            let ref_idx = select_reference_track(ctx.policy, tracks, fragment_end, ctx.all_eos);
            let mut filled = ref_idx
                .map(|i| tracks[i].fragment_filled)
                .unwrap_or_else(|| tracks.iter().any(|t| t.fragment_filled && t.late_gop));
            if ctx.need_new_header {
                filled = true;
            }
            // F4: defer closing while any inter-frame track still has an open delta-head GOP
            // or an in-progress incomplete GOP waiting for its next keyframe.
            if filled && !ctx.need_new_header && !ctx.all_eos {
                let any_open_incomplete = tracks.iter().enumerate().any(|(idx, t)| {
                    !t.intra_only
                        && !t.is_eos
                        && (t.pushed_incomplete_gop
                            || (Some(idx) != ref_idx
                                && t.gops.back().is_some_and(|g| {
                                    g.buffers.first().is_some_and(|b| b.is_delta())
                                        && (!g.final_end_pts || g.end_pts_ns > fragment_end)
                                })))
                });
                if any_open_incomplete {
                    filled = false;
                }
            }
            (ref_idx, filled)
        }
        Policy::KeyframeChunk { .. } | Policy::FragmentOnly { .. } => {
            let fragment_end = cursor.fragment_end_pts_ns.unwrap();
            let ref_idx = select_reference_track(ctx.policy, tracks, fragment_end, ctx.all_eos);
            let filled = !ctx.policy.is_keyframe_chunk() || ctx.need_new_header;
            (ref_idx, filled)
        }
    };

    // Plan each track in order, starting with the reference track when one is chosen.
    let mut order: Vec<usize> = (0..tracks.len()).collect();
    if let Some(ref_idx) = reference_track {
        order.retain(|&i| i != ref_idx);
        order.insert(0, ref_idx);
    }

    let mut chunk_end_pts_ns: Option<u64> = None;
    let mut drains: Vec<TrackDrain> = vec![TrackDrain::None; tracks.len()];
    let mut earlier_empty = true;

    for &idx in &order {
        let is_ref = reference_track == Some(idx)
            || (reference_track.is_none() && chunk_end_pts_ns.is_none());
        let drain = match ctx.policy {
            Policy::Manual => plan_manual_track(&tracks[idx], ctx.all_eos, ctx.need_new_header),
            Policy::DurationChunk {
                chunk_duration_ns, ..
            } => {
                let fragment_end = cursor.fragment_end_pts_ns.unwrap();
                match plan_duration_chunk_track(
                    &tracks[idx],
                    is_ref,
                    chunk_start_pts_ns,
                    chunk_end_pts_ns,
                    fragment_end,
                    chunk_duration_ns,
                    fragment_filled,
                    ctx.timeout,
                    ctx.need_new_header,
                ) {
                    Ok(d) => d,
                    Err(()) => {
                        for t in tracks.iter_mut() {
                            t.clear_readiness();
                        }
                        return StepAction::NeedMoreData;
                    }
                }
            }
            Policy::KeyframeChunk { .. } | Policy::FragmentOnly { .. } => {
                let fragment_end = cursor.fragment_end_pts_ns.unwrap();
                let target = chunk_end_pts_ns.unwrap_or(fragment_end);
                let drain_all = !ctx.policy.is_chunk_mode()
                    && ctx.all_eos
                    && earlier_empty
                    && chunk_end_pts_ns.is_some();
                match plan_whole_gop_track(
                    &tracks[idx],
                    is_ref,
                    target,
                    ctx.policy.is_keyframe_chunk(),
                    ctx.need_new_header,
                    drain_all,
                ) {
                    Ok(d) => d,
                    Err(()) => {
                        for t in tracks.iter_mut() {
                            t.clear_readiness();
                        }
                        return StepAction::NeedMoreData;
                    }
                }
            }
        };

        let track_emptied = match drain {
            TrackDrain::WholeGops { count, .. } => count >= tracks[idx].gops.len(),
            _ => tracks[idx].gops.is_empty(),
        };
        if let Some(preview_end) = preview_drain_end_pts(&tracks[idx], drain) {
            if ctx.policy.is_manual() || ctx.all_eos {
                chunk_end_pts_ns =
                    Some(chunk_end_pts_ns.map_or(preview_end, |c| c.max(preview_end)));
            } else if chunk_end_pts_ns.is_none() {
                chunk_end_pts_ns = Some(preview_end);
            }
        }
        earlier_empty &= track_emptied;
        drains[idx] = drain;
    }

    // Apply all validated drains.
    let mut drained = Vec::with_capacity(tracks.len());
    let mut any_media = false;
    for (idx, track) in tracks.iter_mut().enumerate() {
        let gops = apply_track_drain(track, drains[idx], ctx.policy.is_manual());
        if gops.iter().any(|g| g.buffers.iter().any(|b| !b.is_gap())) {
            any_media = true;
        }
        track.clear_readiness();
        drained.push(gops);
    }

    let any_inter_track_mid_gop = tracks.iter().any(|t| {
        !t.intra_only
            && (t
                .gops
                .back()
                .is_some_and(|g| g.buffers.first().is_some_and(|b| b.is_delta()))
                || (t.pushed_incomplete_gop && !t.is_eos))
    });

    if !any_media {
        let consumed_manual = ctx.policy.is_manual() && {
            let after: usize = tracks.iter().map(|t| t.manual_marker_count()).sum();
            after < manual_markers_before
        };
        let next_pts = chunk_end_pts_ns.or_else(|| {
            if ctx.policy.is_manual() {
                None
            } else {
                tracks
                    .iter()
                    .filter_map(|t| t.gops.back().map(|g| g.earliest_pts_ns))
                    .min()
            }
        });
        let advanced = next_pts.is_some_and(|n| n > chunk_start_pts_ns);
        let close_empty_fragment = fragment_filled
            && !fragment_start
            && !ctx.policy.is_manual()
            && !any_inter_track_mid_gop
            && next_pts.is_some_and(|n| n == chunk_start_pts_ns);
        if advanced || close_empty_fragment || chunk_end_pts_ns.is_some() || consumed_manual {
            let finish_header_drain =
                ctx.need_new_header && tracks.iter().all(|t| t.gops.is_empty());
            let mut start_new_fragment = (fragment_filled && !ctx.need_new_header)
                || finish_header_drain
                || fragment_start
                || (!ctx.policy.is_manual()
                    && !ctx.need_new_header
                    && next_pts
                        .is_some_and(|n| cursor.fragment_end_pts_ns.is_some_and(|end| n >= end)));
            if !ctx.policy.is_manual() && !ctx.need_new_header && any_inter_track_mid_gop {
                start_new_fragment = false;
            }
            return StepAction::AdvanceWithoutMedia {
                next_chunk_start_pts_ns: if advanced || close_empty_fragment {
                    next_pts
                } else {
                    None
                },
                start_new_fragment,
            };
        }
        return StepAction::Idle;
    }

    let final_chunk_end = chunk_end_pts_ns.unwrap_or(chunk_start_pts_ns);
    if ctx.policy.is_keyframe_chunk()
        && cursor
            .fragment_end_pts_ns
            .is_some_and(|end| final_chunk_end >= end)
    {
        fragment_filled = true;
    }
    if ctx.need_new_header {
        fragment_filled = tracks.iter().all(|t| t.gops.is_empty());
    } else if !ctx.policy.is_manual() && any_inter_track_mid_gop {
        fragment_filled = false;
    }

    StepAction::Emit {
        drained,
        chunk_end_pts_ns: final_chunk_end,
        fragment_start,
        fragment_filled,
    }
}

fn preview_drain_end_pts<P: SampleLike>(track: &TrackState<P>, drain: TrackDrain) -> Option<u64> {
    match drain {
        TrackDrain::None | TrackDrain::ConsumeLeadingMarkerOnly => None,
        TrackDrain::WholeGops { count, .. } => {
            if count == 0 || count > track.gops.len() {
                return None;
            }
            let last_idx = track.gops.len() - count;
            Some(track.gops[last_idx].end_pts_ns)
        }
        TrackDrain::SplitOldestGop {
            whole_gops_before,
            split_at,
            ..
        } => {
            if split_at == 0 {
                if whole_gops_before == 0 {
                    return None;
                }
                let last_idx = track.gops.len() - whole_gops_before;
                return Some(track.gops[last_idx].end_pts_ns);
            }
            let target_idx = track.gops.len().checked_sub(whole_gops_before + 1)?;
            let gop = &track.gops[target_idx];
            gop.buffers[split_at..].iter().map(|b| b.pts_ns()).min()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone)]
    struct TestSample {
        id: u32,
        pts_ns: u64,
        dts_ns: Option<i128>,
        delta: bool,
        gap: bool,
        splits: Vec<SplitKind>,
    }

    impl SampleLike for TestSample {
        fn pts_ns(&self) -> u64 {
            self.pts_ns
        }
        fn dts_ns(&self) -> Option<i128> {
            self.dts_ns
        }
        fn is_delta(&self) -> bool {
            self.delta
        }
        fn is_gap(&self) -> bool {
            self.gap
        }
        fn split_markers(&self) -> &[SplitKind] {
            &self.splits
        }
        fn split_markers_mut(&mut self) -> &mut Vec<SplitKind> {
            &mut self.splits
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn range(&mut self, lo: u64, hi: u64) -> u64 {
            lo + (self.next() % (hi - lo + 1))
        }
    }

    fn update_cursor(cursor: &mut CursorState, policy: Policy, next_pts: u64, new_frag: bool) {
        if new_frag {
            cursor.fragment_start_pts_ns = Some(next_pts);
            cursor.fragment_end_pts_ns = match policy {
                Policy::Manual => None,
                Policy::DurationChunk {
                    fragment_duration_ns,
                    ..
                }
                | Policy::KeyframeChunk {
                    fragment_duration_ns,
                }
                | Policy::FragmentOnly {
                    fragment_duration_ns,
                } => Some(next_pts.saturating_add(fragment_duration_ns)),
            };
        }
        cursor.chunk_start_pts_ns = Some(next_pts);
    }

    #[test]
    fn test_f2_header_change_no_deadlock_beyond_fragment_end() {
        let policy = Policy::DurationChunk {
            fragment_duration_ns: 1_000_000_000,
            chunk_duration_ns: 100_000_000,
        };
        let mut tracks = vec![TrackState::<TestSample>::new(false, false)];
        // Remaining open delta-head GOP at 1000ms, 1100ms (end 1200ms), final_end_pts = false.
        tracks[0].pushed_incomplete_gop = true;
        assert!(enqueue_sample(
            &mut tracks[0],
            TestSample {
                id: 1,
                pts_ns: 1_000_000_000,
                dts_ns: None,
                delta: true,
                gap: false,
                splits: vec![],
            },
            1_100_000_000,
            None,
        ));
        assert!(enqueue_sample(
            &mut tracks[0],
            TestSample {
                id: 2,
                pts_ns: 1_100_000_000,
                dts_ns: None,
                delta: true,
                gap: false,
                splits: vec![],
            },
            1_200_000_000,
            None,
        ));
        tracks[0].caps_or_tag_change = true;

        let mut cursor = CursorState {
            fragment_start_pts_ns: Some(0),
            fragment_end_pts_ns: Some(1_000_000_000),
            chunk_start_pts_ns: Some(1_000_000_000),
        };
        refresh_readiness(policy, &mut tracks[0], &cursor);

        let action = step(
            &mut tracks,
            &mut cursor,
            StepContext {
                policy,
                timeout: false,
                all_eos: false,
                need_new_header: true,
            },
        );
        match action {
            StepAction::Emit { drained, .. } => {
                let ids: Vec<u32> = drained[0]
                    .iter()
                    .flat_map(|g| g.buffers.iter().map(|b| b.id))
                    .collect();
                assert_eq!(ids, vec![1, 2]);
                assert!(tracks[0].gops.is_empty());
            }
            other => panic!("expected Emit (no F2 deadlock), got {other:?}"),
        }
    }

    #[test]
    fn test_f3_manual_double_split_progresses_to_completion() {
        let policy = Policy::Manual;
        let mut tracks = vec![TrackState::<TestSample>::new(false, false)];
        let samples = vec![
            (1, 0, false, vec![]),
            (2, 100_000_000, true, vec![]),
            (
                3,
                200_000_000,
                false,
                vec![SplitKind::Fragment, SplitKind::Fragment],
            ),
        ];
        for (id, pts, delta, splits) in samples {
            assert!(enqueue_sample(
                &mut tracks[0],
                TestSample {
                    id,
                    pts_ns: pts,
                    dts_ns: None,
                    delta,
                    gap: false,
                    splits,
                },
                pts + 100_000_000,
                None,
            ));
        }
        tracks[0].is_eos = true;

        let mut cursor = CursorState {
            fragment_start_pts_ns: Some(0),
            fragment_end_pts_ns: None,
            chunk_start_pts_ns: Some(0),
        };

        let mut emitted = Vec::new();
        for _ in 0..10 {
            refresh_readiness(policy, &mut tracks[0], &cursor);
            match step(
                &mut tracks,
                &mut cursor,
                StepContext {
                    policy,
                    timeout: false,
                    all_eos: true,
                    need_new_header: false,
                },
            ) {
                StepAction::Emit {
                    drained,
                    chunk_end_pts_ns,
                    fragment_filled,
                    ..
                } => {
                    for g in &drained[0] {
                        emitted.extend(g.buffers.iter().map(|b| b.id));
                    }
                    update_cursor(&mut cursor, policy, chunk_end_pts_ns, fragment_filled);
                }
                StepAction::AdvanceWithoutMedia { .. } => continue,
                StepAction::Idle => break,
                StepAction::NeedMoreData => panic!("unexpected NeedMoreData at EOS"),
            }
        }
        assert_eq!(emitted, vec![1, 2, 3]);
        assert!(tracks[0].gops.is_empty());
    }

    #[test]
    fn test_single_threaded_production_core_fuzz_20k() {
        let mut rng = Rng(0xA57A_6300_CAFE_BABEu64);
        for case in 0..20_000u64 {
            let mode = rng.range(0, 3);
            let frag_ms = rng.range(400, 2500);
            let chunk_ms = rng.range(50, frag_ms.min(500));
            let policy = match mode {
                0 => Policy::DurationChunk {
                    fragment_duration_ns: frag_ms * 1_000_000,
                    chunk_duration_ns: chunk_ms * 1_000_000,
                },
                1 => Policy::KeyframeChunk {
                    fragment_duration_ns: frag_ms * 1_000_000,
                },
                2 => Policy::FragmentOnly {
                    fragment_duration_ns: frag_ms * 1_000_000,
                },
                _ => Policy::Manual,
            };

            let has_audio = rng.range(0, 1) == 1;
            let frame_ms = rng.range(33, 100);
            let gop_frames = rng.range(5, 35);
            let total_video = rng.range(10, 60);
            let video_start_ms = if has_audio { rng.range(0, 400) } else { 0 };
            let use_timeout = rng.range(0, 3) == 0;

            let mut tracks = vec![TrackState::<TestSample>::new(false, false)];
            if has_audio {
                tracks.push(TrackState::<TestSample>::new(true, false));
            }

            let mut video_queue: VecDeque<(u32, u64, bool, Vec<SplitKind>)> = VecDeque::new();
            let mut expected_video = Vec::new();
            for i in 0..total_video {
                let pts = (video_start_ms + i * frame_ms) * 1_000_000;
                let delta = i % gop_frames != 0;
                let mut splits = Vec::new();
                if policy.is_manual() && i > 0 && !delta && rng.range(0, 2) == 0 {
                    splits.push(SplitKind::Fragment);
                    if rng.range(0, 4) == 0 {
                        splits.push(SplitKind::Fragment);
                    }
                }
                video_queue.push_back((i as u32, pts, delta, splits));
                expected_video.push(i as u32);
            }

            let mut audio_queue: VecDeque<(u32, u64, Vec<SplitKind>)> = VecDeque::new();
            let mut expected_audio = Vec::new();
            if has_audio {
                let total_audio = ((video_start_ms + total_video * frame_ms) / 21) + 2;
                for i in 0..total_audio {
                    let pts = i * 21_000_000;
                    let mut splits = Vec::new();
                    if policy.is_manual() && i > 0 && i % 25 == 0 {
                        splits.push(SplitKind::Fragment);
                    }
                    audio_queue.push_back((i as u32, pts, splits));
                    expected_audio.push(i as u32);
                }
            }

            let mut cursor = CursorState::default();
            let mut emitted_video = Vec::new();
            let mut emitted_audio = Vec::new();

            let mut guard = 0usize;
            loop {
                guard += 1;
                assert!(guard < 10_000, "case {case} ({policy:?}) livelocked");

                // Randomized arrival bursts per track.
                let v_burst = rng.range(1, 5);
                for _ in 0..v_burst {
                    if let Some((id, pts, delta, splits)) = video_queue.pop_front() {
                        assert!(enqueue_sample(
                            &mut tracks[0],
                            TestSample {
                                id,
                                pts_ns: pts,
                                dts_ns: None,
                                delta,
                                gap: false,
                                splits,
                            },
                            pts + frame_ms * 1_000_000,
                            None,
                        ));
                    }
                }
                if video_queue.is_empty() {
                    tracks[0].is_eos = true;
                }
                if has_audio {
                    let a_burst = rng.range(1, 8);
                    for _ in 0..a_burst {
                        if let Some((id, pts, splits)) = audio_queue.pop_front() {
                            assert!(enqueue_sample(
                                &mut tracks[1],
                                TestSample {
                                    id,
                                    pts_ns: pts,
                                    dts_ns: None,
                                    delta: false,
                                    gap: false,
                                    splits,
                                },
                                pts + 21_000_000,
                                None,
                            ));
                        }
                    }
                    if audio_queue.is_empty() {
                        tracks[1].is_eos = true;
                    }
                }

                let all_eos = tracks.iter().all(|t| t.is_eos);
                let timeout = use_timeout && !all_eos && rng.range(0, 7) == 0;

                if cursor.fragment_start_pts_ns.is_none() {
                    if let Some(earliest) = compute_earliest_pts(&tracks, timeout, all_eos, false) {
                        update_cursor(&mut cursor, policy, earliest, true);
                    }
                }

                // Drain loop (mirrors production drain_buffers).
                let mut inner = 0usize;
                loop {
                    inner += 1;
                    assert!(inner < 500, "case {case} ({policy:?}) inner drain loop");
                    for t in tracks.iter_mut() {
                        refresh_readiness(policy, t, &cursor);
                    }
                    match step(
                        &mut tracks,
                        &mut cursor,
                        StepContext {
                            policy,
                            timeout,
                            all_eos,
                            need_new_header: false,
                        },
                    ) {
                        StepAction::Emit {
                            drained,
                            chunk_end_pts_ns,
                            fragment_start,
                            fragment_filled,
                            ..
                        } => {
                            if fragment_start
                                && !policy.is_manual()
                                && let Some(first_v) =
                                    drained[0].first().and_then(|g| g.buffers.first())
                            {
                                assert!(
                                    !first_v.is_delta(),
                                    "case {case} ({policy:?}): fragment started on delta sample {}",
                                    first_v.id
                                );
                            }
                            for g in &drained[0] {
                                emitted_video.extend(g.buffers.iter().map(|b| b.id));
                            }
                            if has_audio {
                                for g in &drained[1] {
                                    emitted_audio.extend(g.buffers.iter().map(|b| b.id));
                                }
                            }
                            update_cursor(&mut cursor, policy, chunk_end_pts_ns, fragment_filled);
                        }
                        StepAction::AdvanceWithoutMedia {
                            next_chunk_start_pts_ns,
                            start_new_fragment,
                        } => {
                            if let Some(next_pts) = next_chunk_start_pts_ns {
                                update_cursor(&mut cursor, policy, next_pts, start_new_fragment);
                            }
                        }
                        StepAction::Idle | StepAction::NeedMoreData => break,
                    }
                }

                if all_eos && tracks.iter().all(|t| t.gops.is_empty()) {
                    break;
                }
            }

            assert_eq!(
                emitted_video, expected_video,
                "case {case} ({policy:?}) video conservation"
            );
            if has_audio {
                assert_eq!(
                    emitted_audio, expected_audio,
                    "case {case} ({policy:?}) audio conservation"
                );
            }
        }
    }

    #[test]
    fn planner_header_drain_waits_for_all_tracks_before_closing_fragment() {
        let policy = Policy::DurationChunk {
            fragment_duration_ns: 2_000_000_000,
            chunk_duration_ns: 100_000_000,
        };
        let mut tracks = vec![TrackState::new(false, false), TrackState::new(true, false)];
        let mut cursor = CursorState::default();

        let make_sample = |id: u32, pts_ns: u64, dur_ns: u64, delta: bool| {
            (
                TestSample {
                    id,
                    pts_ns,
                    dts_ns: Some(pts_ns as i128),
                    delta,
                    gap: false,
                    splits: Vec::new(),
                },
                pts_ns + dur_ns,
                Some((pts_ns + dur_ns) as i128),
            )
        };

        // Video GOP 0: 0..334ms (167ms spacing > 100ms chunk).
        let (s, ep, ed) = make_sample(0, 0, 167_000_000, false);
        assert!(enqueue_sample(&mut tracks[0], s, ep, ed));
        let (s, ep, ed) = make_sample(1, 167_000_000, 167_000_000, true);
        assert!(enqueue_sample(&mut tracks[0], s, ep, ed));
        // Audio has two intra GOPs: 0..334ms and 334..600ms (extends past video's chunk_end).
        let (s, ep, ed) = make_sample(10, 0, 334_000_000, false);
        assert!(enqueue_sample(&mut tracks[1], s, ep, ed));
        let (s, ep, ed) = make_sample(11, 334_000_000, 266_000_000, false);
        assert!(enqueue_sample(&mut tracks[1], s, ep, ed));

        update_cursor(&mut cursor, policy, 0, true);
        tracks[0].fragment_filled = true;

        let step1 = step(
            &mut tracks,
            &mut cursor,
            StepContext {
                policy,
                need_new_header: true,
                all_eos: false,
                timeout: false,
            },
        );
        match step1 {
            StepAction::Emit {
                drained,
                chunk_end_pts_ns,
                fragment_start,
                fragment_filled,
            } => {
                assert!(fragment_start);
                assert_eq!(drained[0].len(), 1);
                assert_eq!(drained[0][0].buffers.len(), 2);
                assert!(
                    !fragment_filled,
                    "intermediate header-drain chunk must not close fragment while track 1 still has old-epoch GOPs"
                );
                update_cursor(&mut cursor, policy, chunk_end_pts_ns, fragment_filled);
            }
            other => panic!("expected Emit, got {other:?}"),
        }

        let step2 = step(
            &mut tracks,
            &mut cursor,
            StepContext {
                policy,
                need_new_header: true,
                all_eos: false,
                timeout: false,
            },
        );
        match step2 {
            StepAction::Emit {
                fragment_start,
                fragment_filled,
                ..
            } => {
                assert!(!fragment_start);
                assert!(
                    fragment_filled,
                    "final header-drain chunk must close fragment once all tracks are empty"
                );
            }
            other => panic!("expected Emit, got {other:?}"),
        }
    }
}
