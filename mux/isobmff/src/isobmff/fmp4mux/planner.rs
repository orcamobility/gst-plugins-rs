// Copyright (C) 2026 Nirbheek Chauhan
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

//! Pure, single-threaded chunk and fragment planner for `fmp4mux`.
//!
//! Both automatic duration-based chunking (`chunk-duration`) and manual splitting
//! (`manual-split`) are planned here against immutable queue snapshots and lowered into the same
//! per-stream [`StreamDrain`] instructions. The core muxer only executes those split instructions
//! mechanically, eliminating global-vs-local readiness disagreements and allowing deterministic,
//! single-threaded unit and fuzz testing without GStreamer pads, clocks, or aggregator threads.

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SplitKind {
    Chunk,
    Fragment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlannerMode {
    ChunkDuration { chunk_duration: gst::ClockTime },
    Manual,
}

#[derive(Debug, Clone)]
pub(crate) struct BufferView {
    pub pts: gst::ClockTime,
    pub is_delta: bool,
    pub split_now: Vec<SplitKind>,
}

#[derive(Debug, Clone)]
pub(crate) struct GopView {
    pub earliest_pts: gst::ClockTime,
    pub end_pts: gst::ClockTime,
    pub final_earliest_pts: bool,
    pub final_end_pts: bool,
    pub buffers: Vec<BufferView>,
}

#[derive(Debug, Clone)]
pub(crate) struct StreamView {
    pub intra_only: bool,
    pub is_eos: bool,
    pub caps_or_tag_change: bool,
    pub pending_split_now: Vec<SplitKind>,
    /// Oldest GOP at the back (`back()`), newest at the front (`front()`).
    pub queued_gops: VecDeque<GopView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StreamReadiness {
    pub fragment_filled: bool,
    pub chunk_filled: bool,
    pub late_gop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamDrain {
    /// Stream contributes no buffers to this chunk/fragment.
    Empty {
        /// Number of leading `split_now` markers to consume from the first queued buffer
        /// (or `pending_split_now` if `queued_gops` is empty).
        consume_split_markers: usize,
    },
    /// Pop `whole_gops` complete GOPs from `queued_gops.pop_back()`, and optionally split
    /// the next GOP after `split_prefix_len` buffers (`0..n` emitted, `n..` retained).
    Take {
        whole_gops: usize,
        split_prefix_len: Option<usize>,
        pushed_incomplete_gop: bool,
        /// Number of `split_now` markers to consume from the first retained buffer (or
        /// `pending_split_now` if `queued_gops` becomes empty).
        consume_split_markers: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanOutcome {
    /// Reference stream is not ready to drain yet (caller returns `AGGREGATOR_FLOW_NEED_DATA`).
    NeedMoreData,
    /// Execute the unified per-stream split plan.
    Drain {
        per_stream: Vec<StreamDrain>,
        closes_fragment: bool,
        chunk_end_pts: Option<gst::ClockTime>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurationStreamPlan {
    Drain {
        cutoff_pts: gst::ClockTime,
        closes_fragment: bool,
    },
    Late {
        closes_fragment: bool,
    },
}

fn plan_duration_stream(
    stream: &StreamView,
    chunk_start_pts: gst::ClockTime,
    chunk_duration: gst::ClockTime,
    fragment_end_pts: gst::ClockTime,
    allow_timeout: bool,
) -> Option<DurationStreamPlan> {
    let oldest_gop = stream.queued_gops.back()?;
    let chunk_end_pts = chunk_start_pts + chunk_duration;
    let is_eos = stream.is_eos;
    let intra_only = stream.intra_only;
    let oldest_starts_with_delta = oldest_gop.buffers.first().is_some_and(|b| b.is_delta);

    // A keyframe GOP starting at or after fragment_end_pts belongs to the next fragment.
    // Use earliest_pts (not start_pts) so a reordered B-frame GOP whose leading I-frame PTS
    // exceeds fragment_end_pts while its B-frames start before fragment_end_pts is not treated
    // as late.
    if fragment_end_pts <= chunk_end_pts && !oldest_starts_with_delta {
        if !intra_only && oldest_gop.earliest_pts >= fragment_end_pts {
            return Some(DurationStreamPlan::Late {
                closes_fragment: true,
            });
        }
        if intra_only && oldest_gop.earliest_pts > fragment_end_pts {
            return Some(DurationStreamPlan::Late {
                closes_fragment: true,
            });
        }
    }

    // Check whether a finalized GOP closes the fragment in this chunk window.
    if oldest_gop.final_end_pts || is_eos {
        if oldest_gop.end_pts >= fragment_end_pts {
            if oldest_gop.end_pts <= chunk_end_pts
                || oldest_gop
                    .buffers
                    .last()
                    .is_some_and(|b| b.pts < chunk_end_pts)
            {
                return Some(DurationStreamPlan::Drain {
                    cutoff_pts: oldest_gop.end_pts,
                    closes_fragment: true,
                });
            }
        } else {
            let newer_reaches_fragment_end = (fragment_end_pts <= chunk_end_pts
                && stream
                    .queued_gops
                    .front()
                    .is_some_and(|newest| newest.end_pts >= fragment_end_pts))
                || stream.queued_gops.iter().any(|gop| {
                    (gop.final_end_pts || is_eos)
                        && gop.end_pts >= fragment_end_pts
                        && gop.buffers.last().is_some_and(|b| b.pts < chunk_end_pts)
                });
            if newer_reaches_fragment_end {
                let mut cutoff = oldest_gop.end_pts;
                for gop in stream.queued_gops.iter().rev() {
                    if (gop.final_end_pts || is_eos) && gop.end_pts <= fragment_end_pts {
                        cutoff = gop.end_pts;
                    } else {
                        break;
                    }
                }
                return Some(DurationStreamPlan::Drain {
                    cutoff_pts: cutoff,
                    closes_fragment: true,
                });
            }
        }
    }

    // Check whether the oldest GOP starts after this chunk window.
    if oldest_gop.earliest_pts > chunk_end_pts {
        return Some(DurationStreamPlan::Late {
            closes_fragment: false,
        });
    }

    // Otherwise check whether enough data is queued for an ordinary chunk.
    if allow_timeout || is_eos {
        return Some(DurationStreamPlan::Drain {
            cutoff_pts: chunk_end_pts,
            closes_fragment: false,
        });
    }

    let (gop_idx, gop) = stream
        .queued_gops
        .iter()
        .enumerate()
        .find(|(_idx, gop)| gop.final_earliest_pts || is_eos)?;
    let last_pts = gop.buffers.last().map(|b| b.pts);

    if gop.end_pts >= chunk_end_pts
        && (gop_idx > 0
            || last_pts.is_some_and(|lp| lp.saturating_sub(chunk_start_pts) > chunk_duration))
    {
        return Some(DurationStreamPlan::Drain {
            cutoff_pts: chunk_end_pts,
            closes_fragment: false,
        });
    }

    None
}

fn manual_stream_readiness(stream: &StreamView) -> StreamReadiness {
    if stream.caps_or_tag_change {
        return StreamReadiness {
            fragment_filled: true,
            chunk_filled: true,
            late_gop: false,
        };
    }

    // Scan from oldest GOP to newest for the first split-now marker.
    for (rev_idx, gop) in stream.queued_gops.iter().rev().enumerate() {
        for (buf_idx, buf) in gop.buffers.iter().enumerate() {
            if let Some(split_kind) = buf.split_now.first().copied() {
                // If the marker sits at index 0 of a subsequent GOP, wait until the preceding
                // GOP has a finalized end PTS (or EOS). If it sits at index 0 of the oldest GOP
                // (rev_idx == 0), any predecessor was already drained so it is immediately ready.
                let ready = if buf_idx == 0 && rev_idx > 0 {
                    let prev_gop = &stream.queued_gops[stream.queued_gops.len() - rev_idx];
                    prev_gop.final_end_pts || stream.is_eos
                } else {
                    gop.final_earliest_pts || stream.is_eos
                };

                if ready {
                    return match split_kind {
                        SplitKind::Fragment => StreamReadiness {
                            fragment_filled: true,
                            chunk_filled: false,
                            late_gop: false,
                        },
                        SplitKind::Chunk => StreamReadiness {
                            fragment_filled: false,
                            chunk_filled: true,
                            late_gop: false,
                        },
                    };
                }
                return StreamReadiness::default();
            }
        }
    }

    // Check pending split-now events waiting after the last queued GOP.
    if let Some(split_kind) = stream.pending_split_now.first().copied() {
        let ready = stream
            .queued_gops
            .front()
            .is_none_or(|gop| gop.final_end_pts || stream.is_eos);
        if ready {
            return match split_kind {
                SplitKind::Fragment => StreamReadiness {
                    fragment_filled: true,
                    chunk_filled: false,
                    late_gop: false,
                },
                SplitKind::Chunk => StreamReadiness {
                    fragment_filled: false,
                    chunk_filled: true,
                    late_gop: false,
                },
            };
        }
    }

    StreamReadiness::default()
}

/// Computes per-stream readiness flags (`fragment_filled`, `chunk_filled`, `late_gop`) for
/// `check_stream_filled()`.
pub(crate) fn stream_readiness(
    mode: PlannerMode,
    stream: &StreamView,
    chunk_start_pts: gst::ClockTime,
    fragment_end_pts: Option<gst::ClockTime>,
) -> StreamReadiness {
    if stream.caps_or_tag_change {
        return StreamReadiness {
            fragment_filled: true,
            chunk_filled: true,
            late_gop: false,
        };
    }

    match mode {
        PlannerMode::Manual => manual_stream_readiness(stream),
        PlannerMode::ChunkDuration { chunk_duration } => {
            let Some(fragment_end_pts) = fragment_end_pts else {
                return StreamReadiness::default();
            };
            match plan_duration_stream(
                stream,
                chunk_start_pts,
                chunk_duration,
                fragment_end_pts,
                false,
            ) {
                Some(DurationStreamPlan::Drain {
                    closes_fragment: true,
                    ..
                }) => StreamReadiness {
                    fragment_filled: true,
                    chunk_filled: false,
                    late_gop: false,
                },
                Some(DurationStreamPlan::Late {
                    closes_fragment: true,
                }) => StreamReadiness {
                    fragment_filled: true,
                    chunk_filled: false,
                    late_gop: true,
                },
                Some(DurationStreamPlan::Drain {
                    closes_fragment: false,
                    ..
                }) => StreamReadiness {
                    fragment_filled: false,
                    chunk_filled: true,
                    late_gop: false,
                },
                Some(DurationStreamPlan::Late {
                    closes_fragment: false,
                }) => StreamReadiness {
                    fragment_filled: false,
                    chunk_filled: true,
                    late_gop: true,
                },
                None => StreamReadiness::default(),
            }
        }
    }
}

/// Plans a single stream's slice in `ChunkDuration` mode given an already-decided
/// `(dequeue_end_pts, closes_fragment)` pair.
///
/// Returns `(StreamDrain, Option<actual_end_pts>)` or `Err(())` if the reference stream needs more
/// data.
fn slice_duration_stream(
    stream: &StreamView,
    dequeue_end_pts: gst::ClockTime,
    fragment_end_pts: gst::ClockTime,
    closes_fragment: bool,
    is_reference: bool,
    need_new_header: bool,
) -> Result<(StreamDrain, Option<gst::ClockTime>), ()> {
    if stream.queued_gops.is_empty() {
        return Ok((
            StreamDrain::Empty {
                consume_split_markers: 0,
            },
            None,
        ));
    }

    // A late keyframe GOP starting at or after fragment_end_pts belongs to the next fragment.
    if closes_fragment
        && !need_new_header
        && !stream.intra_only
        && stream.queued_gops.back().is_some_and(|gop| {
            gop.earliest_pts >= fragment_end_pts && !gop.buffers.first().is_some_and(|b| b.is_delta)
        })
    {
        return Ok((
            StreamDrain::Empty {
                consume_split_markers: 0,
            },
            None,
        ));
    }

    let mut whole_gops = 0usize;
    let mut split_prefix_len = None;
    let mut pushed_incomplete_gop = false;
    let mut actual_end_pts: Option<gst::ClockTime> = None;

    for gop in stream.queued_gops.iter().rev() {
        if closes_fragment {
            if (gop.final_end_pts || stream.is_eos || need_new_header)
                && (gop.end_pts <= dequeue_end_pts
                    || (whole_gops == 0
                        && is_reference
                        && gop.buffers.last().is_some_and(|b| b.pts < dequeue_end_pts)))
            {
                if !gop.final_end_pts && !stream.is_eos && need_new_header {
                    pushed_incomplete_gop = true;
                }
                whole_gops += 1;
                actual_end_pts = Some(gop.end_pts);
                if gop.end_pts >= fragment_end_pts && !stream.intra_only {
                    break;
                }
                continue;
            }
            if whole_gops > 0 {
                break;
            }

            if gop.earliest_pts >= dequeue_end_pts
                || (!gop.final_earliest_pts && !stream.is_eos && !need_new_header)
            {
                break;
            } else if is_reference {
                return Err(());
            } else if !stream.intra_only {
                // Never split a follower inter-frame GOP mid-GOP at a fragment boundary.
                break;
            }
            // Follower intra-only stream (e.g. AAC): fall through to take prefix up to dequeue_end_pts.
        }

        if gop.end_pts <= dequeue_end_pts && (gop.final_end_pts || stream.is_eos || need_new_header)
        {
            if !gop.final_end_pts && !stream.is_eos && need_new_header {
                pushed_incomplete_gop = true;
            }
            whole_gops += 1;
            actual_end_pts = Some(gop.end_pts);
            if gop.end_pts >= fragment_end_pts && !stream.intra_only {
                break;
            }
            continue;
        }

        if gop.earliest_pts >= dequeue_end_pts
            || (!gop.final_earliest_pts && !stream.is_eos && !need_new_header)
        {
            break;
        }

        let mut split_index = None;
        for (idx, buffer) in gop.buffers.iter().enumerate() {
            if buffer.pts < dequeue_end_pts {
                split_index = Some(idx);
            } else if split_index.is_some() {
                break;
            }
        }
        let Some(split_index) = split_index else {
            break;
        };

        if split_index == gop.buffers.len() - 1 {
            if gop.final_end_pts || stream.is_eos || need_new_header {
                if !gop.final_end_pts && !stream.is_eos && need_new_header {
                    pushed_incomplete_gop = true;
                }
                whole_gops += 1;
                actual_end_pts = Some(gop.end_pts);
            }
            break;
        }

        let rem_earliest_pts = gop.buffers[split_index + 1..]
            .iter()
            .map(|b| b.pts)
            .min()
            .unwrap();
        split_prefix_len = Some(split_index + 1);
        actual_end_pts = Some(rem_earliest_pts);
        break;
    }

    if whole_gops == 0 && split_prefix_len.is_none() {
        Ok((
            StreamDrain::Empty {
                consume_split_markers: 0,
            },
            None,
        ))
    } else {
        Ok((
            StreamDrain::Take {
                whole_gops,
                split_prefix_len,
                pushed_incomplete_gop,
                consume_split_markers: 0,
            },
            actual_end_pts,
        ))
    }
}

/// Plans a single stream's slice in `Manual` mode up to its first `split_now` marker (or all
/// queued GOPs on EOS/header-update).
fn slice_manual_stream(
    stream: &StreamView,
    all_eos: bool,
    need_new_header: bool,
) -> (StreamDrain, Option<gst::ClockTime>) {
    let mut whole_gops = 0usize;
    let mut split_prefix_len = None;
    let mut consume_split_markers = 0usize;
    let mut actual_end_pts = None;
    let mut found_marker = false;

    for gop in stream.queued_gops.iter().rev() {
        if let Some(split_idx) = gop.buffers.iter().position(|b| !b.split_now.is_empty()) {
            found_marker = true;
            consume_split_markers = 1;
            if split_idx > 0 {
                let rem_earliest = gop.buffers[split_idx..]
                    .iter()
                    .map(|b| b.pts)
                    .min()
                    .unwrap();
                split_prefix_len = Some(split_idx);
                actual_end_pts = Some(rem_earliest);
            }
            break;
        }

        whole_gops += 1;
        actual_end_pts = Some(gop.end_pts);
    }

    if !found_marker {
        if !stream.pending_split_now.is_empty() {
            consume_split_markers = 1;
        } else if !all_eos && !need_new_header && !stream.is_eos {
            // No marker and not EOS/caps-change: do not drain this stream yet.
            return (
                StreamDrain::Empty {
                    consume_split_markers: 0,
                },
                None,
            );
        }
    }

    if whole_gops == 0 && split_prefix_len.is_none() {
        (
            StreamDrain::Empty {
                consume_split_markers,
            },
            None,
        )
    } else {
        (
            StreamDrain::Take {
                whole_gops,
                split_prefix_len,
                pushed_incomplete_gop: false,
                consume_split_markers,
            },
            actual_end_pts,
        )
    }
}

/// Computes one authoritative [`PlanOutcome`] across all streams.
pub(crate) fn plan_drain(
    mode: PlannerMode,
    streams: &[StreamView],
    chunk_start_pts: gst::ClockTime,
    fragment_end_pts: Option<gst::ClockTime>,
    need_new_header: bool,
    timeout: bool,
    all_eos: bool,
) -> PlanOutcome {
    match mode {
        PlannerMode::Manual => {
            let closes_fragment = streams
                .iter()
                .any(|s| manual_stream_readiness(s).fragment_filled);
            let mut per_stream = Vec::with_capacity(streams.len());
            let mut chunk_end_pts: Option<gst::ClockTime> = None;

            for stream in streams {
                let (drain, end_pts) = slice_manual_stream(stream, all_eos, need_new_header);
                if let Some(end) = end_pts
                    && chunk_end_pts.is_none_or(|cur| cur < end)
                {
                    chunk_end_pts = Some(end);
                }
                per_stream.push(drain);
            }

            PlanOutcome::Drain {
                per_stream,
                closes_fragment,
                chunk_end_pts,
            }
        }
        PlannerMode::ChunkDuration { chunk_duration } => {
            let fragment_end_pts = fragment_end_pts.expect("fragment_end_pts set in Duration mode");
            let allow_timeout = timeout || need_new_header || all_eos;

            let (closes_fragment, planned_cutoff) = if need_new_header {
                let ff = streams.iter().any(|s| {
                    s.caps_or_tag_change
                        || stream_readiness(mode, s, chunk_start_pts, Some(fragment_end_pts))
                            .fragment_filled
                });
                (ff, None)
            } else {
                let mut chosen: Option<DurationStreamPlan> = None;
                let mut fallback_late: Option<DurationStreamPlan> = None;
                for s in streams {
                    if s.queued_gops.is_empty() {
                        continue;
                    }
                    match plan_duration_stream(
                        s,
                        chunk_start_pts,
                        chunk_duration,
                        fragment_end_pts,
                        allow_timeout,
                    ) {
                        Some(plan @ DurationStreamPlan::Drain { .. }) => {
                            chosen = Some(plan);
                            break;
                        }
                        Some(plan @ DurationStreamPlan::Late { .. }) => {
                            if fallback_late.is_none() {
                                fallback_late = Some(plan);
                            }
                        }
                        None => break,
                    }
                }
                match chosen.or(fallback_late) {
                    Some(DurationStreamPlan::Drain {
                        cutoff_pts,
                        closes_fragment,
                    }) => (closes_fragment, Some(cutoff_pts)),
                    Some(DurationStreamPlan::Late { closes_fragment }) => (closes_fragment, None),
                    None => (false, None),
                }
            };

            let mut per_stream = Vec::with_capacity(streams.len());
            let mut chunk_end_pts: Option<gst::ClockTime> = None;

            for stream in streams {
                let is_reference = chunk_end_pts.is_none();
                let dequeue_end_pts = if let Some(end) = chunk_end_pts {
                    end
                } else if let Some(planned) = planned_cutoff {
                    planned
                } else if closes_fragment {
                    let oldest_end = stream
                        .queued_gops
                        .back()
                        .map(|g| g.end_pts)
                        .unwrap_or(fragment_end_pts);
                    std::cmp::max(
                        fragment_end_pts,
                        std::cmp::min(oldest_end, chunk_start_pts + chunk_duration),
                    )
                } else {
                    chunk_start_pts + chunk_duration
                };

                let Ok((drain, end_pts)) = slice_duration_stream(
                    stream,
                    dequeue_end_pts,
                    fragment_end_pts,
                    closes_fragment,
                    is_reference,
                    need_new_header,
                ) else {
                    return PlanOutcome::NeedMoreData;
                };

                if is_reference {
                    if let Some(end) = end_pts {
                        chunk_end_pts = Some(end);
                    } else {
                        let stream_after_chunk = stream.queued_gops.back().is_some_and(|gop| {
                            gop.earliest_pts
                                >= if closes_fragment {
                                    fragment_end_pts
                                } else {
                                    chunk_start_pts + chunk_duration
                                }
                        });
                        if !stream.is_eos
                            && !stream_after_chunk
                            && !(need_new_header && stream.queued_gops.is_empty())
                        {
                            return PlanOutcome::NeedMoreData;
                        }
                    }
                }

                per_stream.push(drain);
            }

            PlanOutcome::Drain {
                per_stream,
                closes_fragment,
                chunk_end_pts,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Pure single-threaded simulator driving [`stream_readiness`] + [`plan_drain`] without any
    /// GStreamer elements, pads, clocks, or threads.
    struct SimBuf {
        id: u32,
        pts: gst::ClockTime,
        end_pts: gst::ClockTime,
        dts: gst::ClockTime,
        is_delta: bool,
        split_now: Vec<SplitKind>,
    }

    struct SimGop {
        start_pts: gst::ClockTime,
        earliest_pts: gst::ClockTime,
        end_pts: gst::ClockTime,
        final_earliest_pts: bool,
        final_end_pts: bool,
        buffers: Vec<SimBuf>,
    }

    struct SimStream {
        intra_only: bool,
        requires_dts: bool,
        is_eos: bool,
        pending_split_now: Vec<SplitKind>,
        queued_gops: VecDeque<SimGop>,
    }

    impl SimStream {
        fn new(intra_only: bool, requires_dts: bool) -> Self {
            Self {
                intra_only,
                requires_dts,
                is_eos: false,
                pending_split_now: Vec::new(),
                queued_gops: VecDeque::new(),
            }
        }

        fn push(&mut self, mut buf: SimBuf) {
            if !self.pending_split_now.is_empty() {
                let mut sp = std::mem::take(&mut self.pending_split_now);
                sp.extend(buf.split_now);
                buf.split_now = sp;
            }
            if !buf.is_delta || self.intra_only {
                let pts = buf.pts;
                let end_pts = buf.end_pts;
                self.queued_gops.push_front(SimGop {
                    start_pts: pts,
                    earliest_pts: pts,
                    end_pts,
                    final_earliest_pts: !self.requires_dts,
                    final_end_pts: false,
                    buffers: vec![buf],
                });
                if let Some(prev) = self.queued_gops.get_mut(1) {
                    prev.end_pts = prev
                        .buffers
                        .last()
                        .map_or(pts, |b| std::cmp::max(b.pts, pts));
                    if !self.requires_dts {
                        prev.final_end_pts = true;
                    }
                    if !prev.final_earliest_pts {
                        prev.final_earliest_pts = true;
                        if let Some(prev_prev) = self.queued_gops.get_mut(2) {
                            prev_prev.final_end_pts = true;
                        }
                    }
                }
            } else if let Some(gop) = self.queued_gops.front_mut() {
                let pts = buf.pts;
                let dts = buf.dts;
                gop.end_pts = std::cmp::max(gop.end_pts, buf.end_pts);
                gop.buffers.push(buf);
                if self.requires_dts {
                    if gop.earliest_pts > pts && !gop.final_earliest_pts {
                        gop.earliest_pts = pts;
                        if let Some(prev) = self.queued_gops.get_mut(1) {
                            prev.end_pts = prev
                                .buffers
                                .last()
                                .map_or(pts, |b| std::cmp::max(b.pts, pts));
                        }
                    }
                    let gop = self.queued_gops.front_mut().unwrap();
                    if gop.start_pts <= dts && !gop.final_earliest_pts {
                        gop.final_earliest_pts = true;
                        if let Some(prev) = self.queued_gops.get_mut(1) {
                            prev.final_end_pts = true;
                        }
                    }
                }
            }
        }

        fn to_view(&self) -> StreamView {
            StreamView {
                intra_only: self.intra_only,
                is_eos: self.is_eos,
                caps_or_tag_change: false,
                pending_split_now: self.pending_split_now.clone(),
                queued_gops: self
                    .queued_gops
                    .iter()
                    .map(|g| GopView {
                        earliest_pts: g.earliest_pts,
                        end_pts: g.end_pts,
                        final_earliest_pts: g.final_earliest_pts,
                        final_end_pts: g.final_end_pts,
                        buffers: g
                            .buffers
                            .iter()
                            .map(|b| BufferView {
                                pts: b.pts,
                                is_delta: b.is_delta,
                                split_now: b.split_now.clone(),
                            })
                            .collect(),
                    })
                    .collect(),
            }
        }

        fn apply_drain(&mut self, drain: &StreamDrain) -> Vec<u32> {
            let mut emitted = Vec::new();
            let consume = match drain {
                StreamDrain::Empty {
                    consume_split_markers,
                } => *consume_split_markers,
                StreamDrain::Take {
                    whole_gops,
                    split_prefix_len,
                    consume_split_markers,
                    ..
                } => {
                    for _ in 0..*whole_gops {
                        let gop = self.queued_gops.pop_back().unwrap();
                        emitted.extend(gop.buffers.into_iter().map(|b| b.id));
                    }
                    if let Some(prefix_len) = split_prefix_len {
                        let gop = self.queued_gops.back_mut().unwrap();
                        let mut bufs = std::mem::take(&mut gop.buffers);
                        gop.buffers = bufs.split_off(*prefix_len);
                        gop.start_pts = gop.buffers[0].pts;
                        gop.earliest_pts = gop.buffers.iter().map(|b| b.pts).min().unwrap();
                        emitted.extend(bufs.into_iter().map(|b| b.id));
                    }
                    *consume_split_markers
                }
            };
            for _ in 0..consume {
                if let Some(gop) = self.queued_gops.back_mut() {
                    if let Some(first) = gop.buffers.first_mut()
                        && !first.split_now.is_empty()
                    {
                        first.split_now.remove(0);
                    }
                } else if !self.pending_split_now.is_empty() {
                    self.pending_split_now.remove(0);
                }
            }
            emitted
        }
    }

    struct SimMux {
        mode: PlannerMode,
        fragment_duration: gst::ClockTime,
        streams: Vec<SimStream>,
        fragment_start_pts: Option<gst::ClockTime>,
        fragment_end_pts: Option<gst::ClockTime>,
        chunk_start_pts: Option<gst::ClockTime>,
        /// Emitted chunks: (is_fragment_start, per_stream_ids)
        chunks: Vec<(bool, Vec<Vec<u32>>)>,
    }

    impl SimMux {
        fn new(
            mode: PlannerMode,
            fragment_duration: gst::ClockTime,
            streams: Vec<SimStream>,
        ) -> Self {
            Self {
                mode,
                fragment_duration,
                streams,
                fragment_start_pts: None,
                fragment_end_pts: None,
                chunk_start_pts: None,
                chunks: Vec::new(),
            }
        }

        fn maybe_init_origin(&mut self) {
            if self.fragment_start_pts.is_some() {
                return;
            }
            let all_ready = self
                .streams
                .iter()
                .all(|s| s.is_eos || s.queued_gops.back().is_some_and(|g| g.final_earliest_pts));
            if !all_ready {
                return;
            }
            if let Some(earliest) = self
                .streams
                .iter()
                .filter_map(|s| s.queued_gops.back().map(|g| g.earliest_pts))
                .min()
            {
                self.fragment_start_pts = Some(earliest);
                self.chunk_start_pts = Some(earliest);
                self.fragment_end_pts = match self.mode {
                    PlannerMode::ChunkDuration { .. } => Some(earliest + self.fragment_duration),
                    PlannerMode::Manual => None,
                };
            }
        }

        fn drain_ready(&mut self, timeout: bool) {
            self.maybe_init_origin();
            let all_eos = self.streams.iter().all(|s| s.is_eos);
            for _ in 0..512 {
                let Some(chunk_start_pts) = self.chunk_start_pts else {
                    break;
                };
                let views: Vec<StreamView> = self.streams.iter().map(|s| s.to_view()).collect();
                if !all_eos && !timeout {
                    let ready = views.iter().all(|v| {
                        let r =
                            stream_readiness(self.mode, v, chunk_start_pts, self.fragment_end_pts);
                        r.fragment_filled || r.chunk_filled || v.is_eos
                    });
                    if !ready {
                        break;
                    }
                }
                let outcome = plan_drain(
                    self.mode,
                    &views,
                    chunk_start_pts,
                    self.fragment_end_pts,
                    false,
                    timeout,
                    all_eos,
                );
                let PlanOutcome::Drain {
                    per_stream,
                    closes_fragment,
                    chunk_end_pts,
                } = outcome
                else {
                    break;
                };

                let mut emitted_any = false;
                let mut consumed_any_marker = false;
                let mut per_stream_ids = Vec::with_capacity(self.streams.len());
                for (stream, drain) in self.streams.iter_mut().zip(&per_stream) {
                    match drain {
                        StreamDrain::Empty {
                            consume_split_markers,
                        }
                        | StreamDrain::Take {
                            consume_split_markers,
                            ..
                        } if *consume_split_markers > 0 => {
                            consumed_any_marker = true;
                        }
                        _ => {}
                    }
                    let ids = stream.apply_drain(drain);
                    if !ids.is_empty() {
                        emitted_any = true;
                    }
                    per_stream_ids.push(ids);
                }

                if !emitted_any {
                    if consumed_any_marker {
                        continue;
                    }
                    // Mirror imp.rs drain_one_chunk() empty-chunk cursor advance: when all
                    // remaining queued GOPs start past the current window, advance chunk_start_pts
                    // to the earliest queued GOP so late GOPs drain cleanly.
                    let next_pts = self
                        .streams
                        .iter()
                        .filter_map(|s| s.queued_gops.back().map(|g| g.earliest_pts))
                        .min();
                    if let Some(next_pts) = next_pts
                        && next_pts > chunk_start_pts
                    {
                        if closes_fragment
                            || self.fragment_end_pts.is_some_and(|end| next_pts >= end)
                        {
                            self.fragment_start_pts = Some(next_pts);
                            if matches!(self.mode, PlannerMode::ChunkDuration { .. }) {
                                self.fragment_end_pts = Some(next_pts + self.fragment_duration);
                            }
                        }
                        self.chunk_start_pts = Some(next_pts);
                        continue;
                    }
                    break;
                }

                let is_frag_start = self.fragment_start_pts == Some(chunk_start_pts);
                self.chunks.push((is_frag_start, per_stream_ids));

                if let Some(end) = chunk_end_pts {
                    if closes_fragment {
                        self.fragment_start_pts = Some(end);
                        if matches!(self.mode, PlannerMode::ChunkDuration { .. }) {
                            self.fragment_end_pts = Some(end + self.fragment_duration);
                        }
                    }
                    self.chunk_start_pts = Some(end);
                } else {
                    break;
                }
            }
        }
    }

    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^ (z >> 31)
        }
        fn range(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
            lo + (self.next_u64() % (hi_inclusive - lo + 1))
        }
    }

    #[test]
    fn single_threaded_f1_overlap_and_late_video_with_aac() {
        // Prod F1 (1ns/10ms/70ms overlap) single-threaded
        for overlap_ns in [1u64, 10_000_000, 70_000_000] {
            let mut mux = SimMux::new(
                PlannerMode::ChunkDuration {
                    chunk_duration: gst::ClockTime::from_mseconds(100),
                },
                gst::ClockTime::from_seconds(2),
                vec![SimStream::new(false, true)],
            );
            let pts_list: &[(u64, u64, bool)] = &[
                (0, 150_000_000, false),
                (150, 150_000_000, true),
                (300, 150_000_000, true),
                (450, 150_000_000, true),
                (600, 150_000_000, true),
                (750, 150_000_000, true),
                (900, 150_000_000, true),
                (1050, 150_000_000, true),
                (1200, 150_000_000, true),
                (1350, 150_000_000, true),
                (1500, 150_000_000, true),
                (1650, 150_000_000, true),
                (1800, 70_000_000, true),
                (1870, 150_000_000, true),
                (2020, 80_000_000 + overlap_ns, true),
                (2100, 150_000_000, false),
                (2250, 150_000_000, true),
                (2400, 150_000_000, true),
            ];
            for (i, &(pts_ms, dur_ns, is_delta)) in pts_list.iter().enumerate() {
                let pts = gst::ClockTime::from_mseconds(pts_ms);
                mux.streams[0].push(SimBuf {
                    id: i as u32,
                    pts,
                    end_pts: pts + gst::ClockTime::from_nseconds(dur_ns),
                    dts: pts,
                    is_delta,
                    split_now: Vec::new(),
                });
                mux.drain_ready(false);
            }
            mux.streams[0].is_eos = true;
            mux.drain_ready(false);

            let frag_firsts: Vec<u32> = mux
                .chunks
                .iter()
                .filter(|(fs, _)| *fs)
                .map(|(_, per)| per[0][0])
                .collect();
            assert_eq!(frag_firsts, vec![0, 15], "overlap_ns={overlap_ns}");
        }

        // Astra §1.2: AAC starts at 90ms, video starts at K2100 (> F=2090)
        let mut mux = SimMux::new(
            PlannerMode::ChunkDuration {
                chunk_duration: gst::ClockTime::from_mseconds(100),
            },
            gst::ClockTime::from_seconds(2),
            vec![SimStream::new(false, true), SimStream::new(true, false)],
        );
        for (i, pts_ms) in [2100u64, 2250, 2400, 2550].iter().enumerate() {
            let pts = gst::ClockTime::from_mseconds(*pts_ms);
            mux.streams[0].push(SimBuf {
                id: i as u32,
                pts,
                end_pts: pts + gst::ClockTime::from_mseconds(150),
                dts: pts,
                is_delta: i != 0,
                split_now: Vec::new(),
            });
        }
        for k in 0u64..125 {
            let pts = gst::ClockTime::from_mseconds(90)
                + gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
            let next = gst::ClockTime::from_mseconds(90)
                + gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
            mux.streams[1].push(SimBuf {
                id: k as u32,
                pts,
                end_pts: next,
                dts: pts,
                is_delta: false,
                split_now: Vec::new(),
            });
            mux.drain_ready(false);
        }
        mux.streams[0].is_eos = true;
        mux.streams[1].is_eos = true;
        mux.drain_ready(false);

        let vid_ids: Vec<u32> = mux
            .chunks
            .iter()
            .flat_map(|(_, per)| per[0].iter().copied())
            .collect();
        assert_eq!(vid_ids, vec![0, 1, 2, 3]);
        for (fs, per) in &mux.chunks {
            if *fs && !per[0].is_empty() {
                assert_eq!(per[0][0], 0, "video must start on keyframe 0");
            }
        }
    }

    #[test]
    fn single_threaded_manual_split_index0_and_eos_edge_cases() {
        // Astra §2.12: index-0 marker on oldest GOP after predecessor drained + EOS with marker
        let mut mux = SimMux::new(
            PlannerMode::Manual,
            gst::ClockTime::from_seconds(2),
            vec![SimStream::new(false, true)],
        );
        for (i, pts_ms) in [0u64, 150, 300, 450].iter().enumerate() {
            let pts = gst::ClockTime::from_mseconds(*pts_ms);
            mux.streams[0].push(SimBuf {
                id: i as u32,
                pts,
                end_pts: pts + gst::ClockTime::from_mseconds(150),
                dts: pts,
                is_delta: i % 2 != 0,
                split_now: if i == 2 {
                    vec![SplitKind::Fragment]
                } else {
                    Vec::new()
                },
            });
            mux.drain_ready(false);
        }
        mux.streams[0].is_eos = true;
        mux.drain_ready(false);

        let all_ids: Vec<u32> = mux
            .chunks
            .iter()
            .flat_map(|(_, per)| per[0].iter().copied())
            .collect();
        assert_eq!(all_ids, vec![0, 1, 2, 3]);
        assert!(mux.streams[0].queued_gops.is_empty());
    }

    #[test]
    fn fuzz_planner_single_threaded_20k() {
        // Deterministic, single-threaded 20,000-case fuzz over multi-stream interleavings,
        // overlapping/absent durations, VFR jitter, B-frames, partial EOS, and live timeouts.
        for case in 0u64..20_000 {
            let mut rng =
                SplitMix64(0x51A7_E001u64.wrapping_add(case.wrapping_mul(0x9e3779b97f4a7c15)));
            let chunk_ms = [50u64, 100, 200, 300][rng.range(0, 3) as usize];
            let frag_ms = [1000u64, 2000, 3000][rng.range(0, 2) as usize];
            let interval_ms = [33u64, 50, 66, 100, 150, 200, 350][rng.range(0, 6) as usize];
            let gop_frames = rng.range(3, 25) as u32;
            let num_gops = rng.range(2, 4) as u32;
            let with_audio = rng.range(0, 1) == 1;
            let video_eos_early = with_audio && rng.range(0, 1) == 1;
            let dur_mode = rng.range(0, 3);
            let jitter = rng.range(0, (interval_ms / 2).min(40));
            let bframes = rng.range(0, 4) == 0;

            let streams = if with_audio {
                vec![SimStream::new(false, true), SimStream::new(true, false)]
            } else {
                vec![SimStream::new(false, true)]
            };
            let mut mux = SimMux::new(
                PlannerMode::ChunkDuration {
                    chunk_duration: gst::ClockTime::from_mseconds(chunk_ms),
                },
                gst::ClockTime::from_mseconds(frag_ms),
                streams,
            );

            let mut keyframe_ids = HashSet::new();
            let mut vid_bufs = Vec::new();
            let mut id = 0u32;
            if bframes {
                let mut dts_ms = 0u64;
                for gop in 0..num_gops as u64 {
                    let gop_len = (gop_frames.max(4) / 4) as u64;
                    let base = gop * gop_len * 160;
                    for grp in 0..gop_len {
                        let gb = base + grp * 160;
                        for (off, is_kf) in
                            [(120u64, grp == 0), (0, false), (40, false), (80, false)]
                        {
                            if is_kf {
                                keyframe_ids.insert(id);
                            }
                            let pts = gst::ClockTime::from_mseconds(gb + off);
                            let dts = gst::ClockTime::from_mseconds(dts_ms);
                            vid_bufs.push(SimBuf {
                                id,
                                pts,
                                end_pts: pts + gst::ClockTime::from_mseconds(40),
                                dts,
                                is_delta: !is_kf,
                                split_now: Vec::new(),
                            });
                            id += 1;
                            dts_ms += 40;
                        }
                    }
                }
            } else {
                let total = gop_frames * num_gops;
                let mut pts_ms = rng.range(0, 100);
                let mut pts_vec = Vec::with_capacity(total as usize);
                for i in 0..total {
                    if i % gop_frames == 0 {
                        keyframe_ids.insert(i);
                    }
                    pts_vec.push(pts_ms);
                    let step =
                        interval_ms.saturating_sub(jitter).max(10) + rng.range(0, jitter * 2);
                    pts_ms += step;
                }
                let end_ms = pts_ms;
                for (i, &p_ms) in pts_vec.iter().enumerate() {
                    let next = pts_vec.get(i + 1).copied().unwrap_or(end_ms);
                    let actual = next.saturating_sub(p_ms).max(1);
                    let dur_ms = match dur_mode {
                        0 => actual,
                        1 => actual + rng.range(1, 80),
                        2 => (actual / 2).max(1),
                        _ => 0,
                    };
                    let pts = gst::ClockTime::from_mseconds(p_ms);
                    vid_bufs.push(SimBuf {
                        id: i as u32,
                        pts,
                        end_pts: pts + gst::ClockTime::from_mseconds(dur_ms),
                        dts: pts,
                        is_delta: !keyframe_ids.contains(&(i as u32)),
                        split_now: Vec::new(),
                    });
                }
                id = total;
            }

            let video_end_ms = vid_bufs
                .iter()
                .map(|b| b.end_pts.mseconds())
                .max()
                .unwrap_or(0);
            let mut aud_bufs = Vec::new();
            if with_audio {
                let aud_end = video_end_ms + if video_eos_early { 1000 } else { 0 };
                let aud_count = (aud_end * 48) / 1024 + 2;
                for k in 0..aud_count {
                    let pts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
                    let next =
                        gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
                    aud_bufs.push(SimBuf {
                        id: k as u32,
                        pts,
                        end_pts: next,
                        dts: pts,
                        is_delta: false,
                        split_now: Vec::new(),
                    });
                }
            }

            // Deterministically interleave video and audio arrivals in random bursts
            let mut vi = 0usize;
            let mut ai = 0usize;
            while vi < vid_bufs.len() || ai < aud_bufs.len() {
                let take_vid = if vi >= vid_bufs.len() {
                    false
                } else if ai >= aud_bufs.len() {
                    true
                } else {
                    vid_bufs[vi].dts <= aud_bufs[ai].pts
                };
                if take_vid {
                    let b = std::mem::replace(
                        &mut vid_bufs[vi],
                        SimBuf {
                            id: 0,
                            pts: gst::ClockTime::ZERO,
                            end_pts: gst::ClockTime::ZERO,
                            dts: gst::ClockTime::ZERO,
                            is_delta: false,
                            split_now: Vec::new(),
                        },
                    );
                    vi += 1;
                    mux.streams[0].push(b);
                    if video_eos_early && vi == vid_bufs.len() {
                        mux.streams[0].is_eos = true;
                    }
                } else {
                    let b = std::mem::replace(
                        &mut aud_bufs[ai],
                        SimBuf {
                            id: 0,
                            pts: gst::ClockTime::ZERO,
                            end_pts: gst::ClockTime::ZERO,
                            dts: gst::ClockTime::ZERO,
                            is_delta: false,
                            split_now: Vec::new(),
                        },
                    );
                    ai += 1;
                    mux.streams[1].push(b);
                }
                mux.drain_ready(false);
            }
            for s in &mut mux.streams {
                s.is_eos = true;
            }
            mux.drain_ready(false);

            // Assert invariants
            let emitted_vid: Vec<u32> = mux
                .chunks
                .iter()
                .flat_map(|(_, per)| per[0].iter().copied())
                .collect();
            assert_eq!(
                emitted_vid,
                (0..id).collect::<Vec<_>>(),
                "case={case} sample loss/dup"
            );
            assert!(
                mux.streams.iter().all(|s| s.queued_gops.is_empty()),
                "case={case} retained samples after EOS"
            );
            let mut waiting_first_vid = false;
            for (is_frag_start, per) in &mux.chunks {
                if *is_frag_start {
                    waiting_first_vid = true;
                }
                if waiting_first_vid && !per[0].is_empty() {
                    let first_id = per[0][0];
                    assert!(
                        keyframe_ids.contains(&first_id),
                        "case={case} fragment started on non-keyframe id={first_id} (chunk={chunk_ms} frag={frag_ms} interval={interval_ms} gop={gop_frames} audio={with_audio} early_eos={video_eos_early} dur_mode={dur_mode} bframes={bframes})"
                    );
                    waiting_first_vid = false;
                }
            }
        }
    }
}
