// Copyright (C) 2021 Sebastian Dröge <sebastian@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0
//

use gst::prelude::*;
use mp4_atom::{Atom, ReadAtom as _, ReadFrom as _};
use tempfile::tempdir;

use std::{fs::File, path::Path, thread};

pub mod support;
use support::{ExpectedConfiguration, check_ftyp_output, check_mvhd_sanity};

use crate::support::check_trak_sanity;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstisobmff::plugin_register_static().unwrap();
    });
}

fn to_completion(pipeline: &gst::Pipeline) {
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");

    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }

    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
}

fn check_fragment_header(harness: &mut gst_check::Harness) {
    let buf = harness.pull().unwrap();
    assert_eq!(buf.flags(), gst::BufferFlags::HEADER);
}

fn check_first_fragment_header(harness: &mut gst_check::Harness) {
    let buf = harness.pull().unwrap();
    assert_eq!(
        buf.flags(),
        gst::BufferFlags::DISCONT | gst::BufferFlags::HEADER
    );
    check_fragment_header(harness)
}

fn test_buffer_flags_single_stream(cmaf: bool, set_dts: bool, caps: gst::Caps) {
    let mut h = if cmaf {
        gst_check::Harness::new("cmafmux")
    } else {
        gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"))
    };

    // 5s fragment duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h.set_src_caps(caps);
    h.play();

    let output_offset = if cmaf {
        gst::ClockTime::ZERO
    } else {
        (60 * 60 * 1000).seconds()
    };

    // Push 7 buffers of 1s each, 1st and 6 buffer without DELTA_UNIT flag
    for i in 0..7 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            if set_dts {
                buffer.set_dts(i.seconds());
            }
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 5 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    if set_dts {
        assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));
    }

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    if set_dts {
        assert_eq!(
            fragment_header.dts(),
            Some(gst::ClockTime::ZERO + output_offset)
        );
    }
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for i in 0..5 {
        let buffer = h.pull().unwrap();
        if i == 4 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
        if set_dts {
            assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
        }
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    h.push_event(gst::event::Eos::new());

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(5.seconds() + output_offset));
    if set_dts {
        assert_eq!(fragment_header.dts(), Some(5.seconds() + output_offset));
    }
    assert_eq!(fragment_header.duration(), Some(2.seconds()));

    for i in 5..7 {
        let buffer = h.pull().unwrap();
        if i == 6 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
        if set_dts {
            assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
        }
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_buffer_flags_single_h264_stream_cmaf() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    test_buffer_flags_single_stream(true, true, caps);
}

#[test]
fn test_buffer_flags_single_h264_stream_iso() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    test_buffer_flags_single_stream(false, true, caps);
}

#[test]
fn test_buffer_flags_single_vp9_stream_iso() {
    init();

    let caps = gst::Caps::builder("video/x-vp9")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("profile", "0")
        .field("chroma-format", "4:2:0")
        .field("bit-depth-luma", 8u32)
        .field("bit-depth-chroma", 8u32)
        .field("colorimetry", "bt709")
        .build();

    test_buffer_flags_single_stream(false, false, caps);
}

#[test]
fn test_buffer_flags_single_av1_stream_cmaf() {
    init();

    let caps = gst::Caps::builder("video/x-av1")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("profile", "main")
        .field("tier", "main")
        .field("level", "4.1")
        .field("chroma-format", "4:2:0")
        .field("bit-depth-luma", 8u32)
        .field("bit-depth-chroma", 8u32)
        .field("colorimetry", "bt709")
        .build();

    test_buffer_flags_single_stream(true, false, caps);
}

#[test]
fn test_buffer_flags_multi_stream() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 7 buffers of 1s each, 1st and last buffer without DELTA_UNIT flag
    for i in 0..7 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 5 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h1.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );

            let ev = loop {
                let ev = h2.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h1.crank_single_clock_wait().unwrap();

    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(
        fragment_header.dts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for i in 0..5 {
        for j in 0..2 {
            let buffer = h1.pull().unwrap();
            if i == 4 && j == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }

            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));

            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(5.seconds() + output_offset));
    assert_eq!(fragment_header.dts(), Some(5.seconds() + output_offset));
    assert_eq!(fragment_header.duration(), Some(2.seconds()));

    for i in 5..7 {
        for j in 0..2 {
            let buffer = h1.pull().unwrap();
            if i == 6 && j == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_live_timeout() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    h1.use_testclock();

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 7 buffers of 1s each, 1st and last buffer without DELTA_UNIT flag
    for i in 0..7 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 5 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        // Skip buffer 4th and 6th buffer (end of fragment / stream)
        if i == 4 || i == 6 {
            continue;
        } else {
            let mut buffer = gst::Buffer::with_size(1).unwrap();
            {
                let buffer = buffer.get_mut().unwrap();
                buffer.set_pts(i.seconds());
                buffer.set_dts(i.seconds());
                buffer.set_duration(gst::ClockTime::SECOND);
            }
            assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
        }

        if i == 2 {
            let ev = loop {
                let ev = h1.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );

            let ev = loop {
                let ev = h2.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h1.crank_single_clock_wait().unwrap();

    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(
        fragment_header.dts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for i in 0..5 {
        for j in 0..2 {
            // Skip gap events that don't result in buffers
            if j == 1 && i == 4 {
                // Advance time and crank the clock another time. This brings us at the end of the
                // EOS.
                h1.crank_single_clock_wait().unwrap();
                continue;
            }

            let buffer = h1.pull().unwrap();
            if i == 4 && j == 0 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else if i == 5 && j == 0 {
                assert_eq!(buffer.flags(), gst::BufferFlags::HEADER);
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }

            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));

            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(5.seconds() + output_offset));
    assert_eq!(fragment_header.dts(), Some(5.seconds() + output_offset));
    assert_eq!(fragment_header.duration(), Some(2.seconds()));

    for i in 5..7 {
        for j in 0..2 {
            // Skip gap events that don't result in buffers
            if j == 1 && i == 6 {
                continue;
            }

            let buffer = h1.pull().unwrap();
            if i == 6 && j == 0 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_gap_events() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    h1.use_testclock();

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 7 buffers of 1s each, 1st and last buffer without DELTA_UNIT flag
    for i in 0..7 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 5 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        // Replace buffer 3 and 6 with a gap event
        if i == 3 || i == 6 {
            let ev = gst::event::Gap::builder(i.seconds())
                .duration(gst::ClockTime::SECOND)
                .build();
            assert!(h2.push_event(ev));
        } else {
            let mut buffer = gst::Buffer::with_size(1).unwrap();
            {
                let buffer = buffer.get_mut().unwrap();
                buffer.set_pts(i.seconds());
                buffer.set_dts(i.seconds());
                buffer.set_duration(gst::ClockTime::SECOND);
            }
            assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
        }

        if i == 2 {
            let ev = loop {
                let ev = h1.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );

            let ev = loop {
                let ev = h2.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h1.crank_single_clock_wait().unwrap();

    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(
        fragment_header.dts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for i in 0..5 {
        for j in 0..2 {
            // Skip gap events that don't result in buffers
            if j == 1 && i == 3 {
                continue;
            }

            let buffer = h1.pull().unwrap();
            if i == 4 && j == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }

            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));

            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(5.seconds() + output_offset));
    assert_eq!(fragment_header.dts(), Some(5.seconds() + output_offset));
    assert_eq!(fragment_header.duration(), Some(2.seconds()));

    for i in 5..7 {
        for j in 0..2 {
            // Skip gap events that don't result in buffers
            if j == 1 && i == 6 {
                continue;
            }

            let buffer = h1.pull().unwrap();
            if i == 6 && j == 0 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_single_stream_short_gops() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    // 5s fragment duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 8 buffers of 1s each, 1st, 4th and 7th buffer without DELTA_UNIT flag
    for i in 0..8 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 3 && i != 6 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 || i == 7 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            let fku_time = if i == 2 { 5.seconds() } else { 8.seconds() };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(fku_time),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(
        fragment_header.dts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(fragment_header.duration(), Some(3.seconds()));

    for i in 0..3 {
        let buffer = h.pull().unwrap();
        if i == 2 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    h.push_event(gst::event::Eos::new());

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(3.seconds() + output_offset));
    assert_eq!(fragment_header.dts(), Some(3.seconds() + output_offset));
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for i in 3..8 {
        let buffer = h.pull().unwrap();
        if i == 7 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_single_stream_long_gops() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    // 5s fragment duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 10 buffers of 1s each, 1st and 7th buffer without DELTA_UNIT flag
    for i in 0..10 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 6 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 || i == 7 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            let fku_time = if i == 2 { 5.seconds() } else { 11.seconds() };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(fku_time),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(
        fragment_header.dts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(fragment_header.duration(), Some(6.seconds()));

    for i in 0..6 {
        let buffer = h.pull().unwrap();
        if i == 5 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    h.push_event(gst::event::Eos::new());

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(6.seconds() + output_offset));
    assert_eq!(fragment_header.dts(), Some(6.seconds() + output_offset));
    assert_eq!(fragment_header.duration(), Some(4.seconds()));

    for i in 6..10 {
        let buffer = h.pull().unwrap();
        if i == 9 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_buffer_multi_stream_short_gops() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 9 buffers of 1s each, 1st, 4th and 7th buffer without DELTA_UNIT flag
    for i in 0..9 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 3 && i != 6 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 || i == 8 {
            let ev = loop {
                let ev = h1.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            let fku_time = if i == 2 { 5.seconds() } else { 8.seconds() };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(fku_time),
                    all_headers: true,
                    count: 0
                }
            );

            let ev = loop {
                let ev = h2.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(fku_time),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    let fragment_header = h1.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(
        fragment_header.pts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(
        fragment_header.dts(),
        Some(gst::ClockTime::ZERO + output_offset)
    );
    assert_eq!(fragment_header.duration(), Some(3.seconds()));

    for i in 0..3 {
        for j in 0..2 {
            let buffer = h1.pull().unwrap();
            if i == 2 && j == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }

            assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));

            if j == 0 {
                assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
            } else {
                assert!(buffer.dts().is_none());
            }
            assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
        }
    }

    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());

    for frag_range in [3..6, 6..9] {
        let frag_start = frag_range.start.seconds();
        let fragment_header = h1.pull().unwrap();
        assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
        assert_eq!(fragment_header.pts(), Some(frag_start + output_offset));
        assert_eq!(fragment_header.dts(), Some(frag_start + output_offset));
        assert_eq!(fragment_header.duration(), Some(3.seconds()));

        let last_i = frag_range.end - 1;
        for i in frag_range {
            for j in 0..2 {
                let buffer = h1.pull().unwrap();
                if i == last_i && j == 1 {
                    assert_eq!(
                        buffer.flags(),
                        gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                    );
                } else {
                    assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
                }
                assert_eq!(buffer.pts(), Some(i.seconds() + output_offset));
                if j == 0 {
                    assert_eq!(buffer.dts(), Some(i.seconds() + output_offset));
                } else {
                    assert!(buffer.dts().is_none());
                }
                assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
            }
        }
    }

    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_single_stream_manual_fragment() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    // fragment duration long enough to be ignored, 1s chunk duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.hours());

    h.set_src_caps(caps);
    h.play();

    // request fragment at 4 seconds, should be created at 11th buffer
    h.element()
        .unwrap()
        .emit_by_name::<()>("split-at-running-time", &[&4.seconds()]);

    // Push 15 buffers of 0.5s each, 1st, 11th and 16th buffer without DELTA_UNIT flag
    for i in 0..20 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 10 && i != 15 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(4.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO));

    // first fragment
    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(gst::ClockTime::ZERO));
    assert_eq!(fragment_header.dts(), Some(gst::ClockTime::ZERO));
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for buffer_idx in 0..10 {
        let buffer = h.pull().unwrap();
        if buffer_idx == 9 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(buffer_idx * 500.mseconds()));
        assert_eq!(buffer.dts(), Some(buffer_idx * 500.mseconds()));
        assert_eq!(buffer.duration(), Some(500.mseconds()));
    }

    // second manual fragment
    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(5.seconds()));
    assert_eq!(fragment_header.dts(), Some(5.seconds()));
    assert_eq!(fragment_header.duration(), Some(2500.mseconds()));

    for buffer_idx in 0..5 {
        let buffer = h.pull().unwrap();
        if buffer_idx == 4 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(
            buffer.pts(),
            Some(5.seconds() + buffer_idx * 500.mseconds())
        );
        assert_eq!(
            buffer.dts(),
            Some(5.seconds() + buffer_idx * 500.mseconds())
        );
        assert_eq!(buffer.duration(), Some(500.mseconds()));
    }

    h.push_event(gst::event::Eos::new());

    // There should be the second fragment now
    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(7500.mseconds()));
    assert_eq!(fragment_header.dts(), Some(7500.mseconds()));
    assert_eq!(fragment_header.duration(), Some(2500.mseconds()));

    for buffer_idx in 0..5 {
        let buffer = h.pull().unwrap();
        if buffer_idx == 4 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(
            buffer.pts(),
            Some(7500.mseconds() + buffer_idx * 500.mseconds())
        );
        assert_eq!(
            buffer.dts(),
            Some(7500.mseconds() + buffer_idx * 500.mseconds())
        );
        assert_eq!(buffer.duration(), Some(500.mseconds()));
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_chunking_single_stream_manual_fragment() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    // fragment duration long enough to be ignored, 1s chunk duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.hours());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    // request fragment at 4 seconds, should be created at 11th buffer
    h.element()
        .unwrap()
        .emit_by_name::<()>("split-at-running-time", &[&4.seconds()]);

    // Push 15 buffers of 0.5s each, 1st and 11th buffer without DELTA_UNIT flag
    //
    // Expected output is:
    //   1. fragment start, buffers 1 + 2.
    //   2. chunk, buffers 3 + 4.
    //   3. chunk, buffers 5 + 6.
    //   4. chunk, buffers 7 + 8.
    //   5. chunk, buffers 9 + 10, fragment end.
    //   6. fragment start, buffers 11 + 12.
    //   7. chunk, buffers 13 + 14.
    //   8. chunk, buffer 15.
    for i in 0..15 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 10 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(4.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO));

    // There should be 7 chunks now, and the 1st and 6th are starting a fragment.
    // Each chunk should have two buffers.
    for chunk in 0..7 {
        let chunk_header = h.pull().unwrap();
        if chunk == 0 || chunk == 5 {
            assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        } else {
            assert_eq!(
                chunk_header.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            );
        }
        assert_eq!(chunk_header.pts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.dts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.duration(), Some(1.seconds()));

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();
            if buffer_idx == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(
                buffer.pts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(
                buffer.dts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(buffer.duration(), Some(500.mseconds()));
        }
    }

    h.push_event(gst::event::Eos::new());

    // There should be the remaining chunk now, containing one 500ms buffer.
    for chunk in 7..8 {
        let chunk_header = h.pull().unwrap();
        assert_eq!(
            chunk_header.flags(),
            gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
        );
        assert_eq!(chunk_header.pts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.dts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.duration(), Some(500.mseconds()));

        for buffer_idx in 0..1 {
            let buffer = h.pull().unwrap();
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
            assert_eq!(
                buffer.pts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(
                buffer.dts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(buffer.duration(), Some(500.mseconds()));
        }
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_chunking_single_stream() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    // 5s fragment duration, 1s chunk duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    // Push 15 buffers of 0.5s each, 1st and 11th buffer without DELTA_UNIT flag
    //
    // Expected output is:
    //   1. fragment start, buffers 1 + 2.
    //   2. chunk, buffers 3 + 4.
    //   3. chunk, buffers 5 + 6.
    //   4. chunk, buffers 7 + 8.
    //   5. chunk, buffers 9 + 10, fragment end.
    //   6. fragment start, buffers 11 + 12.
    //   7. chunk, buffers 13 + 14.
    //   8. chunk, buffer 15.
    for i in 0..15 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 10 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO));

    // There should be 7 chunks now, and the 1st and 6th are starting a fragment.
    // Each chunk should have two buffers.
    for chunk in 0..7 {
        let chunk_header = h.pull().unwrap();
        if chunk == 0 || chunk == 5 {
            assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        } else {
            assert_eq!(
                chunk_header.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            );
        }
        assert_eq!(chunk_header.pts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.dts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.duration(), Some(1.seconds()));

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();
            if buffer_idx == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(
                buffer.pts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(
                buffer.dts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(buffer.duration(), Some(500.mseconds()));
        }
    }

    h.push_event(gst::event::Eos::new());

    // There should be the remaining chunk now, containing one 500ms buffer.
    for chunk in 7..8 {
        let chunk_header = h.pull().unwrap();
        assert_eq!(
            chunk_header.flags(),
            gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
        );
        assert_eq!(chunk_header.pts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.dts(), Some(chunk * 1.seconds()));
        assert_eq!(chunk_header.duration(), Some(500.mseconds()));

        for buffer_idx in 0..1 {
            let buffer = h.pull().unwrap();
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
            assert_eq!(
                buffer.pts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(
                buffer.dts(),
                Some((chunk * 2 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(buffer.duration(), Some(500.mseconds()));
        }
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_chunking_multi_stream() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration, 1s chunk duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());
    h1.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    let output_offset = (60 * 60 * 1000).seconds();

    // Push 15 buffers of 0.5s each, 1st and 11th buffer without DELTA_UNIT flag
    //
    // Expected output is:
    //   1. fragment start, buffers 1 + 2.
    //   2. chunk, buffers 3 + 4.
    //   3. chunk, buffers 5 + 6.
    //   4. chunk, buffers 7 + 8.
    //   5. chunk, buffers 9 + 10, fragment end.
    //   6. fragment start, buffers 11 + 12.
    //   7. chunk, buffers 13 + 14.
    //   8. chunk, buffer 15.
    for i in 0..15 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 10 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h1.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );

            let ev = loop {
                let ev = h2.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h1.crank_single_clock_wait().unwrap();

    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO + output_offset));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO + output_offset));

    // There should be 7 chunks now, and the 1st and 6th are starting a fragment.
    // Each chunk should have two buffers.
    for chunk in 0..7 {
        let chunk_header = h1.pull().unwrap();
        if chunk == 0 || chunk == 5 {
            assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        } else {
            assert_eq!(
                chunk_header.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            );
        }
        assert_eq!(
            chunk_header.pts(),
            Some(chunk * 1.seconds() + output_offset)
        );
        assert_eq!(
            chunk_header.dts(),
            Some(chunk * 1.seconds() + output_offset)
        );
        assert_eq!(chunk_header.duration(), Some(1.seconds()));

        for buffer_idx in 0..2 {
            for stream_idx in 0..2 {
                let buffer = h1.pull().unwrap();
                if buffer_idx == 1 && stream_idx == 1 {
                    assert_eq!(
                        buffer.flags(),
                        gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                    );
                } else {
                    assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
                }
                assert_eq!(
                    buffer.pts(),
                    Some((chunk * 2 + buffer_idx) * 500.mseconds() + output_offset)
                );

                if stream_idx == 0 {
                    assert_eq!(
                        buffer.dts(),
                        Some((chunk * 2 + buffer_idx) * 500.mseconds() + output_offset)
                    );
                } else {
                    assert!(buffer.dts().is_none());
                }
                assert_eq!(buffer.duration(), Some(500.mseconds()));
            }
        }
    }

    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());

    // There should be the remaining chunk now, containing one 500ms buffer.
    for chunk in 7..8 {
        let chunk_header = h1.pull().unwrap();
        assert_eq!(
            chunk_header.flags(),
            gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
        );
        assert_eq!(
            chunk_header.pts(),
            Some(chunk * 1.seconds() + output_offset)
        );
        assert_eq!(
            chunk_header.dts(),
            Some(chunk * 1.seconds() + output_offset)
        );
        assert_eq!(chunk_header.duration(), Some(500.mseconds()));

        for buffer_idx in 0..1 {
            for stream_idx in 0..2 {
                let buffer = h1.pull().unwrap();
                if buffer_idx == 0 && stream_idx == 1 {
                    assert_eq!(
                        buffer.flags(),
                        gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                    );
                } else {
                    assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
                }

                assert_eq!(
                    buffer.pts(),
                    Some((chunk * 2 + buffer_idx) * 500.mseconds() + output_offset)
                );
                if stream_idx == 0 {
                    assert_eq!(
                        buffer.dts(),
                        Some((chunk * 2 + buffer_idx) * 500.mseconds() + output_offset)
                    );
                } else {
                    assert!(buffer.dts().is_none());
                }
                assert_eq!(buffer.duration(), Some(500.mseconds()));
            }
        }
    }

    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_chunking_single_stream_gops_after_fragment_end_before_next_chunk_end() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    // 5s fragment duration, 1s chunk duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    // Push 15 buffers of 0.5s each, 1st and 12th buffer without DELTA_UNIT flag
    //
    // Expected output is:
    //   1. fragment start, buffers 1 + 2.
    //   2. chunk, buffers 3 + 4.
    //   3. chunk, buffers 5 + 6.
    //   4. chunk, buffers 7 + 8.
    //   5. chunk, buffers 9 + 10.
    //   6. chunk, buffer 11, fragment end.
    //   7. fragment start, buffers 12 + 13.
    //   8. chunk, buffers 14 + 15.
    for i in 0..15 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 11 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let mut expected_ts = gst::ClockTime::ZERO;
    let mut num_buffers = 0;

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(expected_ts));
    assert_eq!(header.dts(), Some(expected_ts));

    // There should be 7 chunks now, and the 1st and 7th are starting a fragment.
    // Each chunk should have two buffers except for the 6th.
    for chunk in 0..7 {
        let chunk_header = h.pull().unwrap();
        if chunk == 0 || chunk == 6 {
            assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        } else {
            assert_eq!(
                chunk_header.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            );
        }
        assert_eq!(chunk_header.pts(), Some(expected_ts));
        assert_eq!(chunk_header.dts(), Some(expected_ts));
        if chunk == 5 {
            assert_eq!(chunk_header.duration(), Some(500.mseconds()));
        } else {
            assert_eq!(chunk_header.duration(), Some(1.seconds()));
        }

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();
            num_buffers += 1;
            if buffer_idx == 1 || (chunk == 5 && buffer_idx == 0) {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(expected_ts));
            assert_eq!(buffer.dts(), Some(expected_ts));
            assert_eq!(buffer.duration(), Some(500.mseconds()));

            expected_ts += 500.mseconds();

            // Only one buffer in this chunk
            if chunk == 5 && buffer_idx == 0 {
                break;
            }
        }
    }

    h.push_event(gst::event::Eos::new());

    // There should be one remaining chunk now, containing two 500ms buffer.
    for _chunk in 7..8 {
        let chunk_header = h.pull().unwrap();
        assert_eq!(
            chunk_header.flags(),
            gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
        );
        assert_eq!(chunk_header.pts(), Some(expected_ts));
        assert_eq!(chunk_header.dts(), Some(expected_ts));
        assert_eq!(chunk_header.duration(), Some(1.seconds()));

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();
            num_buffers += 1;
            if buffer_idx == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(expected_ts));
            assert_eq!(buffer.dts(), Some(expected_ts));
            assert_eq!(buffer.duration(), Some(500.mseconds()));
            expected_ts += 500.mseconds();
        }
    }

    assert_eq!(num_buffers, 15);

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_chunking_single_stream_gops_after_fragment_end_after_next_chunk_end() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    // 5s fragment duration, 1s chunk duration
    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    // Push 15 buffers of 0.5s each, 1st and 14th buffer without DELTA_UNIT flag.
    //
    // Expected output is:
    //   1. fragment start, buffers 1 + 2.
    //   2. chunk, buffers 3 + 4.
    //   3. chunk, buffers 5 + 6.
    //   4. chunk, buffers 7 + 8.
    //   5. chunk, buffers 9 + 10.
    //   6. chunk, buffers 11 + 12.
    //   7. chunk, buffer 13, fragment end.
    //   8. fragment start, buffers 14 + 15
    for i in 0..15 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 13 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let mut expected_ts = gst::ClockTime::ZERO;
    let mut num_buffers = 0;

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(expected_ts));
    assert_eq!(header.dts(), Some(expected_ts));

    // There should be 7 chunks now, and the 1st is starting a fragment.
    // Each chunk should have two buffers except for the 7th.
    for chunk in 0..7 {
        let chunk_header = h.pull().unwrap();
        if chunk == 0 {
            assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        } else {
            assert_eq!(
                chunk_header.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            );
        }
        assert_eq!(chunk_header.pts(), Some(expected_ts));
        assert_eq!(chunk_header.dts(), Some(expected_ts));
        if chunk == 6 {
            assert_eq!(chunk_header.duration(), Some(500.mseconds()));
        } else {
            assert_eq!(chunk_header.duration(), Some(1.seconds()));
        }

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();
            num_buffers += 1;
            if buffer_idx == 1 || (chunk == 6 && buffer_idx == 0) {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(expected_ts));
            assert_eq!(buffer.dts(), Some(expected_ts));
            assert_eq!(buffer.duration(), Some(500.mseconds()));

            expected_ts += 500.mseconds();

            // Only one buffer in this chunk
            if chunk == 6 && buffer_idx == 0 {
                break;
            }
        }
    }

    h.push_event(gst::event::Eos::new());

    // There should be two remaining chunks now, containing two 500ms buffers.
    // This should start a new fragment.
    for _chunk in 7..8 {
        let chunk_header = h.pull().unwrap();
        assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        assert_eq!(chunk_header.pts(), Some(expected_ts));
        assert_eq!(chunk_header.dts(), Some(expected_ts));
        assert_eq!(chunk_header.duration(), Some(1.seconds()));

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();
            num_buffers += 1;
            if buffer_idx == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }
            assert_eq!(buffer.pts(), Some(expected_ts));
            assert_eq!(buffer.dts(), Some(expected_ts));
            assert_eq!(buffer.duration(), Some(500.mseconds()));
            expected_ts += 500.mseconds();
        }
    }

    assert_eq!(num_buffers, 15);

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_chunking_on_keyframe_single_stream() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    h.element()
        .unwrap()
        .set_property("fragment-duration", 10.seconds());
    h.element()
        .unwrap()
        .set_property_from_str("chunk-mode", "keyframe");

    h.set_src_caps(caps);
    h.play();

    // Push 22 buffers of 0.5s each, 1st, 5th, 9th, 13th, 17th buffer without DELTA_UNIT flag.
    //
    // Expected output is:
    //   1. fragment start, buffers 1, 2, 3, 4.
    //   2. chunk, buffers 5, 6, 7, 8.
    //   3. chunk, buffers 9, 10, 11, 12.
    //   4. chunk, buffers 13, 14, 15, 16.
    //   5. chunk, buffers 17, 18, 19, 20, fragment end.
    //   6. fragment start, buffers 21, 22.
    for i in 0..22 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            // Buffer every 0.5ms and key frame every 2s.
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i % 4 != 0 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }

        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );

    // For 10s fragment duration with key frame every 2s, we expect 5 chunks.
    // Each chunk has 4 buffers.
    for chunk in 0..5 {
        let chunk_header = h.pull().unwrap();

        if chunk == 0 {
            assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);
        } else {
            assert_eq!(
                chunk_header.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            );
        }

        assert_eq!(chunk_header.pts(), Some(chunk * 2.seconds()));
        assert_eq!(chunk_header.dts(), Some(chunk * 2.seconds()));
        assert_eq!(chunk_header.duration(), Some(2.seconds()));

        for buffer_idx in 0..4 {
            let buffer = h.pull().unwrap();

            if buffer_idx == 3 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::MARKER | gst::BufferFlags::DELTA_UNIT
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }

            assert_eq!(
                buffer.pts(),
                Some((chunk * 4 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(
                buffer.dts(),
                Some((chunk * 4 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(buffer.duration(), Some(500.mseconds()));
        }
    }

    h.push_event(gst::event::Eos::new());

    // After EOS there should be the new fragment start with 2 buffers.
    for chunk in 5..6 {
        let chunk_header = h.pull().unwrap();

        assert_eq!(chunk_header.flags(), gst::BufferFlags::HEADER);

        assert_eq!(chunk_header.pts(), Some(chunk * 2.seconds()));
        assert_eq!(chunk_header.dts(), Some(chunk * 2.seconds()));
        assert_eq!(chunk_header.duration(), Some(1.seconds()));

        for buffer_idx in 0..2 {
            let buffer = h.pull().unwrap();

            if buffer_idx == 1 {
                assert_eq!(
                    buffer.flags(),
                    gst::BufferFlags::MARKER | gst::BufferFlags::DELTA_UNIT
                );
            } else {
                assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
            }

            assert_eq!(
                buffer.pts(),
                Some((chunk * 4 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(
                buffer.dts(),
                Some((chunk * 4 + buffer_idx) * 500.mseconds())
            );
            assert_eq!(buffer.duration(), Some(500.mseconds()));
        }
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_early_eos() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    for i in 0..5 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 100.mseconds());
            buffer.set_dts(i * 100.mseconds());
            buffer.set_duration(100.mseconds());

            buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    h.push_event(gst::event::Eos::new());
    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
fn test_roundtrip_vp9_flac() {
    init();

    let pipeline = gst::parse::launch(
        r#"
        videotestsrc num-buffers=99 ! vp9enc ! vp9parse ! mux.
        audiotestsrc num-buffers=149 ! flacenc ! flacparse ! mux.
        isofmp4mux name=mux ! qtdemux name=demux
        demux.audio_0 ! queue ! flacdec ! fakesink
        demux.video_0 ! queue ! vp9dec ! fakesink
        "#,
    )
    .unwrap();
    let pipeline = pipeline.downcast().unwrap();
    to_completion(&pipeline);
}

#[track_caller]
fn test_caps_changed_verify(
    h: &mut gst_check::Harness,
    num_bufs: usize,
    caps_changed: bool,
    chunk: bool,
) {
    for i in 0..num_bufs {
        let b = h.pull().unwrap();
        match (caps_changed, i, chunk) {
            (true, 0, _) => assert_eq!(
                b.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
            ),
            (false, 0, false) | (true, 1, false) => assert_eq!(b.flags(), gst::BufferFlags::HEADER),
            (false, 0, true) | (true, 1, true) => assert_eq!(
                b.flags(),
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT
            ),
            (false, 1, _) | (_, 2.., _) => {
                if i == num_bufs - 1 {
                    assert_eq!(
                        b.flags(),
                        gst::BufferFlags::MARKER | gst::BufferFlags::DELTA_UNIT
                    );
                } else {
                    assert_eq!(b.flags(), gst::BufferFlags::DELTA_UNIT);
                }
            }
        }
    }
}

#[track_caller]
fn test_caps_changed_buffers(
    h: &mut gst_check::Harness,
    num_bufs: u64,
    gop_size: u64,
    caps_change: u64,
    duration: u64,
    key_frame_on_caps_change: bool,
    drop_first_buffer: bool,
) {
    for i in 0..num_bufs {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * duration.mseconds());
            buffer.set_dts(i * duration.mseconds());
            buffer.set_duration(duration.mseconds());

            if i % gop_size != 0 && (i != caps_change || !key_frame_on_caps_change) {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }

        if i == 0 && drop_first_buffer {
            continue;
        }

        if i == caps_change {
            let caps = gst::Caps::builder("video/x-h264")
                .field("width", 1280i32)
                .field("height", 720i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .field("stream-format", "avc")
                .field("alignment", "au")
                .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
                .build();
            h.push_event(gst::event::Caps::new(&caps));
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }
}

#[test]
#[ignore]
fn test_caps_change_at_gop_boundary() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 30, 10, 10, 100, true, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    // Full GOP with HEADER and DISCONT due to caps change
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Full GOP with HEADER but no DISCONT because no caps change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
#[ignore]
fn test_language_change_at_gop_boundary() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    for i in 0..30 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            if i == 10 {
                let mut tl = gst::TagList::new();
                tl.make_mut()
                    .add::<gst::tags::LanguageCode>(&"eng", gst::TagMergeMode::Append);
                let ev = gst::event::Tag::builder(tl).build();
                h.push_event(ev);
            }

            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 100.mseconds());
            buffer.set_dts(i * 100.mseconds());
            buffer.set_duration(100.mseconds());

            if i % 10 != 0 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    // Full GOP with HEADER due to language change
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Full GOP with HEADER but no DISCONT because no caps change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
#[ignore]
fn test_caps_change_at_gop_boundary_multi_stream() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    h1.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps1 = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    let caps2 = gst::Caps::builder("video/x-h264")
        .field("width", 640)
        .field("height", 480)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([4, 3, 2, 1]))
        .build();

    h1.element()
        .unwrap()
        .set_property("fragment-duration", 330.mseconds());

    h1.set_src_caps(caps1);
    h1.play();
    h2.set_src_caps(caps2);
    h2.play();

    for i in 0..21 {
        // caps change on 5th and 20th buffer
        if let Some(caps) = match i {
            5 => Some(
                gst::Caps::builder("video/x-h264")
                    .field("width", 1280i32)
                    .field("height", 720i32)
                    .field("framerate", gst::Fraction::new(30, 1))
                    .field("stream-format", "avc")
                    .field("alignment", "au")
                    .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
                    .build(),
            ),
            20 => Some(
                gst::Caps::builder("video/x-h264")
                    .field("width", 1024)
                    .field("height", 800)
                    .field("framerate", gst::Fraction::new(30, 1))
                    .field("stream-format", "avc")
                    .field("alignment", "au")
                    .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
                    .build(),
            ),
            _ => None,
        } {
            h1.push_event(gst::event::Caps::new(&caps));
        }

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 33.mseconds());
            buffer.set_dts(i * 33.mseconds());
            buffer.set_duration(33.mseconds());

            // GOP size of 5
            if i % 5 != 0 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(2).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 33.mseconds());
            buffer.set_dts(i * 33.mseconds());
            buffer.set_duration(33.mseconds());

            // GOP size of 7
            if i % 7 != 0 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i != 5 {
            continue;
        }

        // reconfigure event
        h1.try_pull_upstream_event().unwrap();
        h2.try_pull_upstream_event().unwrap();
        let ev1 = h1.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent {
                running_time: Some(330.mseconds()),
                all_headers: true,
                count: 0
            }
        );
        let ev2 = h2.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev2).unwrap()
        );
        let ev1 = h1.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent {
                running_time: Some(495.mseconds()),
                all_headers: true,
                count: 0
            }
        );
        let ev2 = h2.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev2).unwrap()
        );
        let ev1 = h1.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent {
                running_time: Some(165.mseconds()),
                all_headers: true,
                count: 0
            }
        );
        let ev2 = h2.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev2).unwrap()
        );
    }

    h1.crank_single_clock_wait().unwrap();
    // Caps change on 6th buffer, 1st stream has complete GOP but 2nd
    // stream GOP is incomplete. Still 2nd stream buffers are pushed
    // because the stream would be missing in the fragment otherwise.
    test_caps_changed_verify(&mut h1, 1 + 1 + 5 + 4, true, false);

    h1.crank_single_clock_wait().unwrap();
    // Caps change on 20th buffer, both streams have complete GOPs, 3
    // from stream #1 and the rest of the old GOP and one complete GOP
    // from stream #2.
    test_caps_changed_verify(&mut h1, 1 + 1 + 5 + 5 + 5 + 3 + 7, true, false);

    // On stream #1 a FKU event for partial GOP and next GOP and on
    // stream #2 just the next GOP FKU because no partial GOP has been
    // pushed.
    assert_eq!(h1.upstream_events_in_queue(), 2);
    assert_eq!(h2.upstream_events_in_queue(), 1);

    h1.crank_single_clock_wait().unwrap();
    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());
    test_caps_changed_verify(&mut h1, 1 + 1 + 8, true, false);

    assert_eq!(h1.buffers_in_queue(), 0);
}

#[test]
fn test_caps_change_at_gop_boundary_chunked_multi_stream() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    h1.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps1 = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    let caps2 = gst::Caps::builder("video/x-h264")
        .field("width", 640)
        .field("height", 480)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([4, 3, 2, 1]))
        .build();

    h1.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());
    h1.element()
        .unwrap()
        .set_property("chunk-duration", 250.mseconds());

    h1.set_src_caps(caps1);
    h1.play();
    h2.set_src_caps(caps2);
    h2.play();

    for i in 0..19 {
        // caps change on 10th and 20th buffer
        if let Some(caps) = match i {
            10 => Some(
                gst::Caps::builder("video/x-h264")
                    .field("width", 1280i32)
                    .field("height", 720i32)
                    .field("framerate", gst::Fraction::new(30, 1))
                    .field("stream-format", "avc")
                    .field("alignment", "au")
                    .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
                    .build(),
            ),
            _ => None,
        } {
            h1.push_event(gst::event::Caps::new(&caps));
        }

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 33.mseconds());
            buffer.set_dts(i * 33.mseconds());
            buffer.set_duration(33.mseconds());

            // GOP size of 5
            if i % 5 != 0 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(2).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 33.mseconds());
            buffer.set_dts(i * 33.mseconds());
            buffer.set_duration(33.mseconds());

            // GOP size of 7
            if i % 7 != 0 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i != 5 {
            continue;
        }

        // reconfigure event
        h1.try_pull_upstream_event().unwrap();
        h2.try_pull_upstream_event().unwrap();
        let ev1 = h1.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent {
                running_time: Some(1.seconds()),
                all_headers: true,
                count: 0
            }
        );
        let ev2 = h2.pull_upstream_event().unwrap();
        assert_eq!(
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
            gst_video::UpstreamForceKeyUnitEvent::parse(&ev2).unwrap()
        );
    }

    h1.crank_single_clock_wait().unwrap();
    // Fragment start chunk
    test_caps_changed_verify(&mut h1, 1 + 1 + 8 + 8, true, false);

    h1.crank_single_clock_wait().unwrap();
    // Early end of chunk due to caps change
    test_caps_changed_verify(&mut h1, 1 + 2 + 1, false, true);

    // Signalling new keyunit for next fragment
    let ev1 = h1.pull_upstream_event().unwrap();
    assert_eq!(
        gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
        gst_video::UpstreamForceKeyUnitEvent {
            running_time: Some(1330.mseconds()),
            all_headers: true,
            count: 0
        }
    );

    // Signalling new keyunit on stream with caps change
    let ev1 = h1.pull_upstream_event().unwrap();
    assert_eq!(
        gst_video::UpstreamForceKeyUnitEvent::parse(&ev1).unwrap(),
        gst_video::UpstreamForceKeyUnitEvent {
            running_time: Some(330.mseconds()),
            all_headers: true,
            count: 0
        }
    );

    h1.crank_single_clock_wait().unwrap();
    // The first chunk of the new fragment
    test_caps_changed_verify(&mut h1, 1 + 1 + 8 + 9, true, false);

    h1.crank_single_clock_wait().unwrap();
    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());
    // The final chunk from EOS
    test_caps_changed_verify(&mut h1, 1 + 1 + 1, false, true);

    assert_eq!(h1.buffers_in_queue(), 0);
}

#[test]
fn test_caps_change_at_gop_boundary_compatible() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(10, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 30, 10, 10, 100, true, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    // Full GOP with HEADER but no DISCONT because compatible caps
    // change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Full GOP with HEADER but no DISCONT because no caps change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
fn test_caps_change_at_gop_boundary_not_allowed() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "rewrite");

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 30, 10, 10, 100, true, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    // Full GOP with HEADER but no DISCONT because caps change not
    // allowed from header-update-modex
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Full GOP with HEADER but no DISCONT because no caps change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
#[ignore]
fn test_caps_change_within_gop() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 20, 10, 5, 100, true, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 5, true, false);

    h.crank_single_clock_wait().unwrap();
    // Reduced GOP with HEADER and DISCONT due to caps change
    test_caps_changed_verify(&mut h, 1 + 1 + 5, true, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Full GOP with HEADER but no DISCONT because no caps change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
fn test_caps_change_within_gop_start_without_key() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 20, 10, 5, 100, true, true);

    // Same as test_caps_change_within_gop() but without the first
    // fragment since all frames are dropped due to missing key frame

    h.crank_single_clock_wait().unwrap();
    // Reduced GOP with HEADER and DISCONT due to caps change
    test_caps_changed_verify(&mut h, 1 + 1 + 5, true, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Full GOP with HEADER but no DISCONT because no caps change
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
#[ignore]
fn test_caps_change_within_gop_chunked() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 300.mseconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 22, 10, 5, 30, true, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 5, true, false);

    h.crank_single_clock_wait().unwrap();
    // Fragment with HEADER and DISCONT due to caps change
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    // Reduced chunk due to GOP end inbetween
    test_caps_changed_verify(&mut h, 1 + 5, false, true);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Everything left until EOS
    test_caps_changed_verify(&mut h, 1 + 2, false, true);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
#[ignore]
fn test_caps_change_within_gop_no_key() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 22, 10, 5, 100, false, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 5, true, false);

    h.crank_single_clock_wait().unwrap();
    // Reduced GOP with HEADER and DISCONT due to caps change
    test_caps_changed_verify(&mut h, 1 + 1 + 5, true, false);
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    h.crank_single_clock_wait().unwrap();
    h.push_event(gst::event::Eos::new());
    // Everything left until EOS
    test_caps_changed_verify(&mut h, 1 + 2, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
fn test_caps_change_before_first_frame() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.element()
        .unwrap()
        .set_property("fragment-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    test_caps_changed_buffers(&mut h, 22, 10, 0, 100, true, false);

    h.crank_single_clock_wait().unwrap();
    // Initial fragment with HEADER and DISCONT
    test_caps_changed_verify(&mut h, 1 + 1 + 10, true, false);

    h.crank_single_clock_wait().unwrap();
    // 2nd fragment with HEADER
    test_caps_changed_verify(&mut h, 1 + 10, false, false);

    assert_eq!(h.buffers_in_queue(), 0);
}

#[test]
fn test_cmaf_manual_split() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    // 5s fragment duration
    // manual-split mode
    h.element()
        .unwrap()
        .set_properties(&[("fragment-duration", &5.seconds()), ("manual-split", &true)]);

    h.set_src_caps(caps);
    h.play();

    // Push 7 buffers of 1s each, 1st and 6 buffer without DELTA_UNIT flag
    for i in 0..7 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 0 && i != 5 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            } else if i == 5 {
                h.push_event(
                    gst::event::CustomDownstream::builder(
                        gst::Structure::builder("FMP4MuxSplitNow").build(),
                    )
                    .build(),
                );
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the first fragment
    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(header.pts(), Some(gst::ClockTime::ZERO));
    assert_eq!(header.dts(), Some(gst::ClockTime::ZERO));

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(gst::ClockTime::ZERO));
    assert_eq!(fragment_header.dts(), Some(gst::ClockTime::ZERO));
    assert_eq!(fragment_header.duration(), Some(5.seconds()));

    for i in 0..5 {
        let buffer = h.pull().unwrap();
        if i == 4 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds()));
        assert_eq!(buffer.dts(), Some(i.seconds()));
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    h.push_event(gst::event::Eos::new());

    let fragment_header = h.pull().unwrap();
    assert_eq!(fragment_header.flags(), gst::BufferFlags::HEADER);
    assert_eq!(fragment_header.pts(), Some(5.seconds()));
    assert_eq!(fragment_header.dts(), Some(5.seconds()));
    assert_eq!(fragment_header.duration(), Some(2.seconds()));

    for i in 5..7 {
        let buffer = h.pull().unwrap();
        if i == 6 {
            assert_eq!(
                buffer.flags(),
                gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::MARKER
            );
        } else {
            assert_eq!(buffer.flags(), gst::BufferFlags::DELTA_UNIT);
        }
        assert_eq!(buffer.pts(), Some(i.seconds()));
        assert_eq!(buffer.dts(), Some(i.seconds()));
        assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND));
    }

    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
}

#[test]
fn test_multi_stream_late_key_frame() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h2.play();

    // 5 frames fit into the fragment +1 otherwise the fragment is
    // just extended, then next frame is key-frame outside fragment
    for i in 0..8 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 6 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the 1st fragment
    h1.crank_single_clock_wait().unwrap();

    // global and fragment header and 5 from from the audio stream (no
    // video) because of the missing key frame
    check_first_fragment_header(&mut h1);
    for _ in 2..7 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 0);

    // 5 frames fit into the fragment, +2 to add key-frame and trigger
    // check.
    for i in 8..15 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 13 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the 2nd fragment
    h1.crank_single_clock_wait().unwrap();

    // fragment header + 8 audio and 7 (GOP size) video
    check_fragment_header(&mut h1);
    for _ in 1..16 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 0);
}

#[test]
fn test_multi_stream_late_key_frame_skips_fragment() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h2.play();

    // 2x5 frames fit into the fragment +1 otherwise the fragment is
    // just extended, then next frame is key-frame outside fragment
    // plus one to trigger drain
    for i in 0..13 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 11 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the 1st fragment
    h1.crank_single_clock_wait().unwrap();

    // global and fragment header and 5 from from the audio stream (no
    // video) because of the missing key frame
    check_first_fragment_header(&mut h1);
    for _ in 2..7 {
        let _ = h1.pull().unwrap();
    }
    // fragment header and 5 from from the audio stream (no video)
    // because of the missing key frame
    check_fragment_header(&mut h1);
    for _ in 1..6 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 0);

    // 5 frames fit into the fragment, +1 to add key-frame and 1 for
    // trigger
    for i in 13..20 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 18 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the next
    // fragment
    h1.crank_single_clock_wait().unwrap();

    // fragment header +7 audio and 7 (GOP size) video
    check_fragment_header(&mut h1);
    for _ in 1..16 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 0);
}

#[test]
fn test_multi_stream_late_key_frame_skips_two_fragments() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());

    h1.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h2.play();

    for i in 0..18 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 16 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the 1st fragment
    h1.crank_single_clock_wait().unwrap();

    // global and fragment header and 5 from from the audio stream (no
    // video) because of the missing key frame
    check_first_fragment_header(&mut h1);
    for _ in 2..7 {
        let _ = h1.pull().unwrap();
    }
    // fragment header and 5 from from the audio stream (no video)
    // because of the missing key frame
    check_fragment_header(&mut h1);
    for _ in 1..6 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 6);

    // fragment header and 5 from from the audio stream (no video)
    // because of the missing key frame
    check_fragment_header(&mut h1);
    for _ in 1..6 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 0);

    // 5 frames fit into the fragment, +1 to add key-frame and 1 for
    // trigger
    for i in 18..25 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i.seconds());
            buffer.set_dts(i.seconds());
            buffer.set_duration(gst::ClockTime::SECOND);
            if i != 23 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // Crank the clock: this should bring us to the end of the next
    // fragment
    h1.crank_single_clock_wait().unwrap();

    // fragment header +7 audio and 7 (GOP size) video
    check_fragment_header(&mut h1);
    for _ in 1..16 {
        let _ = h1.pull().unwrap();
    }
    assert_eq!(h1.buffers_in_queue(), 0);
}

#[test]
fn test_multi_stream_late_2nd_stream() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);

    // 5s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 2.seconds());

    h1.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 44100i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h2.play();

    for i in 0..12 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts((i * 500).mseconds());
            buffer.set_dts((i * 500).mseconds());
            buffer.set_duration(500.mseconds());
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));

        // Only audio for 1st fragment
        if i < 4 {
            // Fire some GAP events to keep GstAggregator running
            if i == 0 || i == 2 {
                let ev = gst::event::Gap::builder((i * 500).mseconds())
                    .duration(1.seconds())
                    .build();
                assert!(h2.push_event(ev));
            }
            continue;
        }

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts((i * 500).mseconds());
            buffer.set_dts((i * 500).mseconds());
            buffer.set_duration(500.mseconds());
            if i != 4 && i != 8 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h2.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    // 1st buffer with 4 x audio buffers only and 2 headers
    h1.crank_single_clock_wait().unwrap();
    check_first_fragment_header(&mut h1);
    for _ in 2..6 {
        let _ = h1.pull().unwrap();
    }

    // 2nd fragment contains 4 x audio and 4 x video buffers + header
    h1.crank_single_clock_wait().unwrap();
    check_fragment_header(&mut h1);
    for _ in 1..9 {
        let _ = h1.pull().unwrap();
    }

    // Get the remaining 4 x audio plus 4 x video with header
    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());
    check_fragment_header(&mut h1);
    for _ in 1..9 {
        let _ = h1.pull().unwrap();
    }

    assert_eq!(h1.buffers_in_queue(), 0);
}

fn test_late_key_frame_sparse(offset: u64, multi_stream: bool, gap_buffer: bool) {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = if multi_stream {
        let h = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);
        Some(h)
    } else {
        None
    };

    let frag_duration = 2000;
    let buffer_duration = 500;

    // 2s fragment duration
    h1.element()
        .unwrap()
        .set_property("fragment-duration", frag_duration.mseconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    if let Some(ref mut h) = h2 {
        h.set_src_caps(
            gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("channels", 1i32)
                .field("rate", 44100i32)
                .field("stream-format", "raw")
                .field("base-profile", "lc")
                .field("profile", "lc")
                .field("level", "2")
                .field(
                    "codec_data",
                    gst::Buffer::from_slice([0x12, 0x08, 0x56, 0xe5, 0x00]),
                )
                .build(),
        );
        h.play();
    }

    let mut pts = 0;

    // calculate fragment buffers from headers + video buffers + audio
    // buffers
    let buffers_per_frag = frag_duration / buffer_duration;
    let skip = offset / buffer_duration - 1;
    let mut skipped = skip;

    // first fragment with 2 headers, subsequent fragments have only one
    let (frag_1_size, frag_2_size, frag_3_size) =
        match (offset < frag_duration, multi_stream, gap_buffer) {
            // First fragment standard, both video and audio filled
            // and two headers, next fragment with one header and as
            // many audio buffers as video buffers are skipped, 3rd
            // fragment standard with audio and video again
            (true, true, true) => (
                2 + 2 * buffers_per_frag,
                1 + skip + 1,
                Some(1 + 2 * buffers_per_frag),
            ),
            (false, false, true) => (2 + buffers_per_frag, 1 + buffers_per_frag, None),
            // Here -1 because the fragment is too large and then
            // fmp4mux does not wait for the audio buffer when the
            // video buffer already arrived to close the first GOP
            (false, true, false) => (2 + 3 * buffers_per_frag, 1 + 2 * buffers_per_frag, None),
            // The fragment is extended until the GOP is closed, means
            // 1.5 x GOP (6) audio buffers and 4 (GOP) video buffers
            // plus 2 headers for first fragment, then a full fragment
            // afterwards plus header.
            (true, true, false) => (2 + 2 * buffers_per_frag + 2, 1 + 2 * buffers_per_frag, None),
            (false, true, true) => (
                2 + 2 * buffers_per_frag,
                1 + buffers_per_frag,
                Some(1 + 2 * buffers_per_frag),
            ),
            (_, _, _) => (2 + buffers_per_frag, 1 + buffers_per_frag, None),
        };

    let n_bufs = 3 * buffers_per_frag + 3;
    // Make sure that the test is not blocking on buffer push() while
    // waiting for output to be pulled but this is not possible
    // because the clock is waiting until advanced, this situation may
    // happen in GstAggregator
    let clk = h1.testclock().unwrap();

    // 0 is idle, 1 is crank, 2 is quit
    let crank_trigger = std::sync::Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new()));
    let crank_trigger2 = std::sync::Arc::clone(&crank_trigger);
    let fwd_clock = thread::spawn(move || {
        let (lock, cond) = &*crank_trigger;
        loop {
            let mut state = lock.lock().unwrap();
            if *state == 0 {
                state = cond.wait(state).unwrap();
            }
            match *state {
                1 => {
                    *state = 0;
                    drop(state);
                    if !gap_buffer {
                        clk.wait_for_next_pending_id();
                        clk.crank();
                    }
                }
                2 => break,
                _ => unreachable!(),
            }
        }
    });

    for i in 0..n_bufs {
        {
            let (lock, cond) = &*crank_trigger2;
            let mut state = lock.lock().unwrap();
            *state = 1;
            cond.notify_one();
        }

        if let Some(ref mut h) = h2 {
            let mut buffer = gst::Buffer::with_size(1).unwrap();
            {
                let buffer = buffer.get_mut().unwrap();
                buffer.set_duration(buffer_duration.mseconds());
                buffer.set_pts((buffer_duration * i).mseconds());
            }
            assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
        }

        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_duration(buffer_duration.mseconds());

            match i - (skip - skipped) {
                0 | 5 | 9 | 13 => buffer.set_pts(pts.mseconds()),
                1..=3 | 6..=8 | 10..=12 | 14..=16 => {
                    buffer.set_pts(pts.mseconds());
                    buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
                }
                4 => {
                    if gap_buffer {
                        let ev = gst::event::Gap::builder(pts.mseconds())
                            .duration(buffer_duration.mseconds())
                            .build();
                        assert!(h1.push_event(ev));
                    }
                    pts += buffer_duration;
                    skipped = skipped.saturating_sub(1);
                    continue;
                }
                _ => unreachable!(),
            }

            buffer.set_dts(buffer.pts());
        }

        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));
        pts += buffer_duration;
    }

    {
        let (lock, cond) = &*crank_trigger2;
        let mut state = lock.lock().unwrap();
        *state = 2;
        cond.notify_one();
    }
    fwd_clock.join().unwrap();

    h1.crank_single_clock_wait().unwrap();
    check_first_fragment_header(&mut h1);
    for _ in 2..frag_1_size {
        let _ = h1.pull().unwrap();
    }

    h1.crank_single_clock_wait().unwrap();
    check_fragment_header(&mut h1);
    for _ in 1..frag_2_size {
        let _ = h1.pull().unwrap();
    }

    if let Some(frag_size) = frag_3_size {
        h1.crank_single_clock_wait().unwrap();
        check_fragment_header(&mut h1);
        for _ in 1..frag_size {
            let _ = h1.pull().unwrap();
        }
    }

    h1.push_event(gst::event::Eos::new());
    if let Some(mut h) = h2 {
        h.push_event(gst::event::Eos::new());
    }
}

#[test]
fn test_single_stream_late_key_frame_sparse() {
    test_late_key_frame_sparse(1_000, false, false)
}

#[test]
fn test_single_stream_late_key_frame_sparse_gap() {
    test_late_key_frame_sparse(1_000, false, true)
}

#[test]
fn test_multi_stream_late_key_frame_sparse() {
    test_late_key_frame_sparse(1_000, true, false)
}

#[test]
fn test_multi_stream_late_key_frame_sparse_gap() {
    test_late_key_frame_sparse(1_000, true, true)
}

#[test]
fn test_single_stream_late_key_frame_sparse_on_frag_boundary() {
    test_late_key_frame_sparse(2_000, false, false)
}

#[test]
fn test_single_stream_late_key_frame_sparse_on_frag_boundary_gap() {
    test_late_key_frame_sparse(2_000, false, true)
}

#[test]
fn test_multi_stream_late_key_frame_sparse_on_frag_boundary() {
    test_late_key_frame_sparse(2_000, true, false)
}

#[test]
fn test_multi_stream_late_key_frame_sparse_on_frag_boundary_gap() {
    test_late_key_frame_sparse(2_000, true, true)
}

fn check_mvex_sanity(maybe_mvex: &Option<mp4_atom::Mvex>) {
    assert!(maybe_mvex.as_ref().is_some_and(|mvex| {
        assert!(mvex.mehd.is_none());
        assert_eq!(mvex.trex.len(), 1);
        let trex0 = &mvex.trex[0];
        assert_eq!(trex0.track_id, 1);
        assert_eq!(trex0.default_sample_description_index, 1);
        assert_eq!(trex0.default_sample_duration, 0);
        assert_eq!(trex0.default_sample_flags, 0);
        assert_eq!(trex0.default_sample_size, 0);
        true
    }));
    // TODO: see if there is anything generic about the stco entries we could check
}

fn check_frag_file_structure(
    location: &Path,
    expected_major_brand: mp4_atom::FourCC,
    expected_minor_version: u32,
    expected_compatible_brands: Vec<mp4_atom::FourCC>,
    expected_config: ExpectedConfiguration,
) {
    let mut required_top_level_boxes: Vec<mp4_atom::FourCC> = vec![
        b"ftyp".into(),
        b"moov".into(),
        b"styp".into(),
        b"moof".into(),
        b"mdat".into(),
    ];

    let mut input = File::open(location).unwrap();
    while let Ok(header) = mp4_atom::Header::read_from(&mut input) {
        println!("header.kind: {:?}", header.kind);
        assert!(required_top_level_boxes.contains(&header.kind));
        let pos = required_top_level_boxes
            .iter()
            .position(|&fourcc| fourcc == header.kind)
            .unwrap_or_else(|| panic!("expected to find a matching fourcc {:?}", header.kind));
        required_top_level_boxes.remove(pos);
        match header.kind {
            mp4_atom::Ftyp::KIND => {
                let ftyp = mp4_atom::Ftyp::read_atom(&header, &mut input).unwrap();
                check_ftyp_output(
                    expected_major_brand,
                    expected_minor_version,
                    &expected_compatible_brands,
                    ftyp,
                );
            }
            mp4_atom::Moov::KIND => {
                let moov = mp4_atom::Moov::read_atom(&header, &mut input).unwrap();
                assert!(moov.meta.is_none());
                assert!(moov.udta.is_none());
                check_mvex_sanity(&moov.mvex);
                check_trak_sanity(&moov.trak, &expected_config);
                check_mvhd_sanity(&moov.mvhd, &expected_config);
            }
            mp4_atom::Styp::KIND => {
                let styp = mp4_atom::Styp::read_atom(&header, &mut input).unwrap();
                assert_eq!(styp.major_brand, expected_major_brand);
                // TODO: check the rest
            }
            mp4_atom::Moof::KIND => {
                let moof = mp4_atom::Moof::read_atom(&header, &mut input).unwrap();
                assert_eq!(moof.mfhd.sequence_number, 1);
                assert_eq!(moof.traf.len(), 1);
                let traf0 = &moof.traf[0];
                assert!(
                    traf0
                        .tfdt
                        .as_ref()
                        .is_some_and(|tfdt| { tfdt.base_media_decode_time == 0 })
                );
                assert_eq!(traf0.tfhd.track_id, 1);
                assert!(traf0.tfhd.base_data_offset.is_none());
                if expected_config.is_audio {
                    // TODO: work out why this isn't always Some()
                    // assert!(traf0.tfhd.default_sample_duration.is_some());
                } else {
                    assert_eq!(traf0.tfhd.default_sample_duration, Some(100));
                }
                assert!(traf0.tfhd.default_sample_size.is_none());
                assert!(traf0.tfhd.sample_description_index.is_none());
                if expected_config.is_audio {
                    assert_eq!(traf0.tfhd.default_sample_flags, Some(0x02800000));
                } else {
                    assert_eq!(traf0.tfhd.default_sample_flags, Some(0x01010000));
                }
                assert_eq!(traf0.trun.len(), 1);
                let trun = traf0.trun.first().unwrap();
                if expected_config.is_audio {
                    // This offset and count is a bit arbitrary, since its codec specific
                    assert!(trun.data_offset.is_some_and(|offset| offset >= 112));
                    assert!(trun.samples.len() >= 3);
                } else {
                    assert_eq!(trun.data_offset, Some(184));
                    assert_eq!(trun.samples.len(), 10);
                }
                // TODO: this could check the entries.
            }
            mp4_atom::Mdat::KIND => {
                let mdat = mp4_atom::Mdat::read_atom(&header, &mut input).unwrap();
                assert!(!mdat.data.is_empty());
            }
            _ => {
                panic!("Unexpected top level box: {:?}", header.kind);
            }
        }
    }
    assert!(
        required_top_level_boxes.is_empty(),
        "expected all top level boxes to be found, but these were missed: {required_top_level_boxes:?}"
    );
}

#[test]
fn test_fmux_boxes() {
    init();

    let video_enc = "x264enc";
    let filename = format!("frag_{video_enc}.mp4").to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=10 ! {video_enc} ! isofmp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    check_frag_file_structure(
        location,
        b"iso6".into(),
        0,
        vec![b"iso6".into()],
        ExpectedConfiguration {
            has_stss: true,
            is_fragmented: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_cmaf_fmux_boxes() {
    init();

    let video_enc = "x264enc";
    let filename = format!("cmaf_{video_enc}.mp4").to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=10 ! {video_enc} ! cmafmux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    check_frag_file_structure(
        location,
        b"cmf2".into(),
        0,
        vec![b"cmf2".into(), b"iso6".into(), b"cmfc".into()],
        ExpectedConfiguration {
            has_stss: true,
            has_taic: false,
            is_fragmented: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_dash_fmux_boxes() {
    init();

    let video_enc = "x264enc";
    let filename = format!("dash_{video_enc}.mp4").to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "videotestsrc num-buffers=10 ! {video_enc} ! dashmp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        panic!("could not build encoding pipeline")
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");

    check_frag_file_structure(
        location,
        b"msdh".into(),
        0,
        vec![b"iso6".into(), b"dums".into(), b"msdh".into()],
        ExpectedConfiguration {
            has_stss: true,
            is_fragmented: true,
            ..Default::default()
        },
    );
}

#[test]
fn test_flac_fmux_boxes() {
    init();

    let filename = "flac_fmp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=10 ! flacenc ! flacparse ! isofmp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
    let s = location.to_str().unwrap();
    println!("s = {s:?}");
    check_frag_file_structure(
        location,
        b"iso6".into(),
        0,
        vec![b"iso6".into()],
        ExpectedConfiguration {
            is_audio: true,
            is_fragmented: true,
            audio_channel_count: 1,
            audio_sample_rate: 44100.into(),
            audio_sample_size: 8,
            ..Default::default()
        },
    );
}

#[test]
fn test_ac3_fmux_boxes() {
    init();

    let filename = "ac3_fmp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=10 ! audio/x-raw,channels=2 ! avenc_ac3 bitrate=192000 ! isofmp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
    let s = location.to_str().unwrap();
    println!("s = {s:?}");
    check_frag_file_structure(
        location,
        b"iso6".into(),
        0,
        vec![b"dby1".into(), b"iso6".into()],
        ExpectedConfiguration {
            is_audio: true,
            is_fragmented: true,
            audio_channel_count: 2,
            audio_sample_rate: 44100.into(),
            audio_sample_size: 16,
            ..Default::default()
        },
    );
}

#[test]
fn test_eac3_fmux_boxes() {
    init();

    let filename = "eac3_fmp4.mp4".to_string();
    let temp_dir = tempdir().unwrap();
    let temp_file_path = temp_dir.path().join(filename);
    let location = temp_file_path.as_path();
    let pipeline_text = format!(
        "audiotestsrc num-buffers=10 ! audio/x-raw,channels=2 ! avenc_eac3 bitrate=192000 ! isofmp4mux ! filesink location={location:?}"
    );

    let Ok(pipeline) = gst::parse::launch(&pipeline_text) else {
        println!("could not build encoding pipeline");
        return;
    };
    pipeline
        .set_state(gst::State::Playing)
        .expect("Unable to set the pipeline to the `Playing` state");
    for msg in pipeline.bus().unwrap().iter_timed(gst::ClockTime::NONE) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                panic!(
                    "Error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                );
            }
            _ => (),
        }
    }
    pipeline
        .set_state(gst::State::Null)
        .expect("Unable to set the pipeline to the `Null` state");
    let s = location.to_str().unwrap();
    println!("s = {s:?}");
    check_frag_file_structure(
        location,
        b"iso6".into(),
        0,
        vec![b"dby1".into(), b"iso6".into()],
        ExpectedConfiguration {
            is_audio: true,
            is_fragmented: true,
            audio_channel_count: 2,
            audio_sample_rate: 44100.into(),
            audio_sample_size: 16,
            ..Default::default()
        },
    );
}

fn test_fmp4_bayer_roundtrip(bayer_format: &str) {
    let Ok(pipeline) = gst::parse::launch(&format!(
        "videotestsrc num-buffers=10 ! rgb2bayer ! video/x-bayer,format={bayer_format} ! mux. \
         isofmp4mux name=mux ! filesink name=sink"
    )) else {
        println!("could not build muxing pipeline");
        return;
    };

    let pipeline = pipeline.downcast::<gst::Pipeline>().unwrap();

    let dir = tempdir().unwrap();
    let mut location = dir.path().to_owned();
    location.push("test.mp4");

    let sink = pipeline.by_name("sink").unwrap();
    sink.set_property("location", location.to_str().expect("Unexpected filename"));

    to_completion(&pipeline);

    // Now demux and decode
    let Ok(pipeline) = gst::parse::launch(
        "filesrc name=src ! qtdemux name=demux \
         demux.video_0 ! queue ! bayer2rgb ! fakesink",
    ) else {
        panic!("could not build demuxing pipeline")
    };
    let pipeline = pipeline.downcast::<gst::Pipeline>().unwrap();
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", location.display().to_string());
    to_completion(&pipeline);
}

// 8-bit formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr() {
    init();
    test_fmp4_bayer_roundtrip("bggr");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg() {
    init();
    test_fmp4_bayer_roundtrip("gbrg");
}

#[test]
fn fmp4_bayer_roundtrip_grbg() {
    init();
    test_fmp4_bayer_roundtrip("grbg");
}

#[test]
fn fmp4_bayer_roundtrip_rggb() {
    init();
    test_fmp4_bayer_roundtrip("rggb");
}

// 10-bit LE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr10le() {
    init();
    test_fmp4_bayer_roundtrip("bggr10le");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg10le() {
    init();
    test_fmp4_bayer_roundtrip("gbrg10le");
}

#[test]
fn fmp4_bayer_roundtrip_grbg10le() {
    init();
    test_fmp4_bayer_roundtrip("grbg10le");
}

#[test]
fn fmp4_bayer_roundtrip_rggb10le() {
    init();
    test_fmp4_bayer_roundtrip("rggb10le");
}

// 10-bit BE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr10be() {
    init();
    test_fmp4_bayer_roundtrip("bggr10be");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg10be() {
    init();
    test_fmp4_bayer_roundtrip("gbrg10be");
}

#[test]
fn fmp4_bayer_roundtrip_grbg10be() {
    init();
    test_fmp4_bayer_roundtrip("grbg10be");
}

#[test]
fn fmp4_bayer_roundtrip_rggb10be() {
    init();
    test_fmp4_bayer_roundtrip("rggb10be");
}

// 12-bit LE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr12le() {
    init();
    test_fmp4_bayer_roundtrip("bggr12le");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg12le() {
    init();
    test_fmp4_bayer_roundtrip("gbrg12le");
}

#[test]
fn fmp4_bayer_roundtrip_grbg12le() {
    init();
    test_fmp4_bayer_roundtrip("grbg12le");
}

#[test]
fn fmp4_bayer_roundtrip_rggb12le() {
    init();
    test_fmp4_bayer_roundtrip("rggb12le");
}

// 12-bit BE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr12be() {
    init();
    test_fmp4_bayer_roundtrip("bggr12be");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg12be() {
    init();
    test_fmp4_bayer_roundtrip("gbrg12be");
}

#[test]
fn fmp4_bayer_roundtrip_grbg12be() {
    init();
    test_fmp4_bayer_roundtrip("grbg12be");
}

#[test]
fn fmp4_bayer_roundtrip_rggb12be() {
    init();
    test_fmp4_bayer_roundtrip("rggb12be");
}

// 14-bit LE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr14le() {
    init();
    test_fmp4_bayer_roundtrip("bggr14le");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg14le() {
    init();
    test_fmp4_bayer_roundtrip("gbrg14le");
}

#[test]
fn fmp4_bayer_roundtrip_grbg14le() {
    init();
    test_fmp4_bayer_roundtrip("grbg14le");
}

#[test]
fn fmp4_bayer_roundtrip_rggb14le() {
    init();
    test_fmp4_bayer_roundtrip("rggb14le");
}

// 14-bit BE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr14be() {
    init();
    test_fmp4_bayer_roundtrip("bggr14be");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg14be() {
    init();
    test_fmp4_bayer_roundtrip("gbrg14be");
}

#[test]
fn fmp4_bayer_roundtrip_grbg14be() {
    init();
    test_fmp4_bayer_roundtrip("grbg14be");
}

#[test]
fn fmp4_bayer_roundtrip_rggb14be() {
    init();
    test_fmp4_bayer_roundtrip("rggb14be");
}

// 16-bit LE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr16le() {
    init();
    test_fmp4_bayer_roundtrip("bggr16le");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg16le() {
    init();
    test_fmp4_bayer_roundtrip("gbrg16le");
}

#[test]
fn fmp4_bayer_roundtrip_grbg16le() {
    init();
    test_fmp4_bayer_roundtrip("grbg16le");
}

#[test]
fn fmp4_bayer_roundtrip_rggb16le() {
    init();
    test_fmp4_bayer_roundtrip("rggb16le");
}

// 16-bit BE formats (4 patterns)
#[test]
fn fmp4_bayer_roundtrip_bggr16be() {
    init();
    test_fmp4_bayer_roundtrip("bggr16be");
}

#[test]
fn fmp4_bayer_roundtrip_gbrg16be() {
    init();
    test_fmp4_bayer_roundtrip("gbrg16be");
}

#[test]
fn fmp4_bayer_roundtrip_grbg16be() {
    init();
    test_fmp4_bayer_roundtrip("grbg16be");
}

#[test]
fn fmp4_bayer_roundtrip_rggb16be() {
    init();
    test_fmp4_bayer_roundtrip("rggb16be");
}

// Test that drain does not stall when a fragment boundary is reached
// and all remaining GOPs start after fragment_end_pts. Without the fix
// the while loop breaks with empty GOPs and repeated aggregate calls
// produce nothing.
#[test]
fn test_fragment_filled_gop_starts_after_fragment_end_chunked() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h1.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());
    h1.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    // Keyframe at PTS 0 with GOP extending to 5.5s.
    // No further keyframes until 10.5s.
    for i in 0..30 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 21 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    h1.crank_single_clock_wait().unwrap();

    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );

    // The first GOP runs until the keyframe at 10.5s, so chunks continue
    // draining across the 5s fragment target without stalling until fragment 2
    // starts at 10.5s.
    let mut num_chunks = 0u32;
    while h1.buffers_in_queue() > 0 {
        let buf = h1.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            num_chunks += 1;
        }
    }

    assert!(
        num_chunks > 10,
        "Expected greater than 10 chunks, got {}",
        num_chunks
    );

    h1.push_event(gst::event::Eos::new());
}

// Test that a GOP extending far past the fragment boundary is split
// correctly. Without the fix the entire GOP would be pushed as one
// chunk, producing a chunk much larger than chunk_duration.
#[test]
fn test_large_gop_split_at_fragment_boundary_chunked() {
    init();

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    let mut h = gst_check::Harness::new("cmafmux");

    h.element()
        .unwrap()
        .set_property("fragment-duration", 5.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 1.seconds());

    h.set_src_caps(caps);
    h.play();

    // 22 buffers of 0.5s each. 1st and 22nd buffer are key frames.
    // GOP1 spans 0-10.5s (21 buffers), GOP2 is [10.5s] (1 buffer).
    // Fragment ends at 5s with GOP1 extending 5.5s past it.
    for i in 0..22 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * 500.mseconds());
            buffer.set_dts(i * 500.mseconds());
            buffer.set_duration(500.mseconds());
            if i != 0 && i != 21 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));

        if i == 2 {
            let ev = loop {
                let ev = h.pull_upstream_event().unwrap();
                if ev.type_() != gst::EventType::Reconfigure
                    && ev.type_() != gst::EventType::Latency
                {
                    break ev;
                }
            };

            assert_eq!(ev.type_(), gst::EventType::CustomUpstream);
            assert_eq!(
                gst_video::UpstreamForceKeyUnitEvent::parse(&ev).unwrap(),
                gst_video::UpstreamForceKeyUnitEvent {
                    running_time: Some(5.seconds()),
                    all_headers: true,
                    count: 0
                }
            );
        }
    }

    h.crank_single_clock_wait().unwrap();

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );

    let mut num_buffers = 0;
    let mut max_chunk_duration = gst::ClockTime::ZERO;
    let mut fragment_starts = Vec::new();
    let mut drain_queue = |h: &mut gst_check::Harness| {
        while h.buffers_in_queue() > 0 {
            let buf = h.pull().unwrap();
            if buf.flags().contains(gst::BufferFlags::HEADER) {
                if let Some(dur) = buf.duration() {
                    max_chunk_duration = std::cmp::max(max_chunk_duration, dur);
                }
                if buf.flags() == gst::BufferFlags::HEADER {
                    fragment_starts.push((buf.pts().unwrap(), buf.offset()));
                }
            } else {
                num_buffers += 1;
            }
        }
    };

    // verify each chunk is ≤ chunk_duration and count data buffers.
    drain_queue(&mut h);

    h.push_event(gst::event::Eos::new());

    // Pull all events first, blocking on EOS until the aggregator has finished
    // processing and pushed all remaining buffers downstream.
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    drain_queue(&mut h);

    assert!(
        max_chunk_duration <= 1.seconds(),
        "Large chunk detected: duration {:?} exceeds chunk_duration",
        max_chunk_duration
    );
    assert_eq!(num_buffers, 22);
    assert_eq!(
        fragment_starts,
        vec![(gst::ClockTime::ZERO, 1), (10_500.mseconds(), 2)]
    );
}

#[test]
fn test_caps_change_gap_exceeding_chunk_duration_chunked() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property_from_str("header-update-mode", "caps");
    h.element()
        .unwrap()
        .set_property("fragment-duration", 2.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 100.mseconds());

    let low_caps = gst::Caps::builder("video/x-h264")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(10, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    let high_caps = gst::Caps::builder("video/x-h264")
        .field("width", 2880i32)
        .field("height", 1620i32)
        .field("framerate", gst::Fraction::new(20, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([5, 6, 7, 8]))
        .build();

    h.set_src_caps(low_caps);
    h.play();

    // Push 3 low-res frames so the first chunk drains
    for i in 0..3u64 {
        let pts = (i * 100).mseconds();
        let mut buf = gst::Buffer::with_size(4).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(pts);
            buf.set_dts(pts);
            if i > 0 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }

    let first_buf = h.pull().unwrap();
    assert_eq!(
        first_buf.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    let base_pts = first_buf.pts().unwrap();
    let post_start = 1.seconds();
    let mut media_pts = Vec::new();
    let mut post_headers = Vec::new();
    let mut record_buf = |buf: gst::Buffer| {
        let pts = buf.pts().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            if pts >= base_pts + post_start {
                post_headers.push(buf.flags());
            }
        } else {
            media_pts.push(pts);
        }
    };
    while h.buffers_in_queue() > 0 {
        record_buf(h.pull().unwrap());
    }

    h.set_src_caps(high_caps);

    // Push high-res frames after a gap longer than chunk-duration
    for i in 0..12u64 {
        let pts = post_start + (i * 50).mseconds();
        let mut buf = gst::Buffer::with_size(4).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(pts);
            buf.set_dts(pts);
            if i > 0 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }

    // Wait for a post-caps-change frame before EOS
    loop {
        let buf = h.pull().unwrap();
        let is_post_media = !buf.flags().contains(gst::BufferFlags::HEADER)
            && buf.pts().unwrap() >= base_pts + post_start;
        record_buf(buf);
        if is_post_media {
            break;
        }
    }
    while h.buffers_in_queue() > 0 {
        record_buf(h.pull().unwrap());
    }

    h.push_event(gst::event::Eos::new());
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);
    while h.buffers_in_queue() > 0 {
        record_buf(h.pull().unwrap());
    }

    // Output after the change starts with a new init segment and a new fragment
    assert!(post_headers.len() >= 2);
    assert_eq!(
        post_headers[0],
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    assert_eq!(post_headers[1], gst::BufferFlags::HEADER);

    let post_total = media_pts
        .iter()
        .filter(|&&pts| pts >= base_pts + post_start)
        .count();
    assert_eq!(post_total, 12);
    assert_eq!(media_pts.len(), 3 + 12);
}

#[test]
fn test_gap_event_exceeding_fragment_duration_chunked() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));

    h.element()
        .unwrap()
        .set_property("fragment-duration", 2.seconds());
    h.element()
        .unwrap()
        .set_property("chunk-duration", 500.mseconds());

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(20, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([1, 2, 3, 4]))
        .build();

    h.set_src_caps(caps);
    h.play();

    // 1s of frames fills two 500ms chunks of fragment 1
    for i in 0..20u64 {
        let pts = (i * 50).mseconds();
        let mut buf = gst::Buffer::with_size(4).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(pts);
            buf.set_dts(pts);
            buf.set_duration(50.mseconds());
            if i > 0 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }

    // GAP 1..2.5s crosses the 2s length limit
    assert!(
        h.push_event(
            gst::event::Gap::builder(1.seconds())
                .duration(1500.mseconds())
                .build()
        )
    );

    // Next GOP should start fragment 2 before EOS
    for i in 0..20u64 {
        let pts = (2500 + i * 50).mseconds();
        let mut buf = gst::Buffer::with_size(4).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(pts);
            buf.set_dts(pts);
            buf.set_duration(50.mseconds());
            if i > 0 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }

    let init_header = h.pull().unwrap();
    assert_eq!(
        init_header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    let base_pts = init_header.pts().unwrap();

    // Wait for a post-gap frame before EOS
    let mut chunk_headers = Vec::new();
    let mut media_pts = Vec::new();
    loop {
        let buf = h.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            chunk_headers.push((buf.flags(), buf.pts().unwrap() - base_pts, buf.offset()));
        } else {
            let pts = buf.pts().unwrap() - base_pts;
            media_pts.push(pts);
            if pts >= 2500.mseconds() {
                break;
            }
        }
    }

    let mut fku_times = Vec::new();
    while let Some(ev) = h.try_pull_upstream_event() {
        if ev.type_() == gst::EventType::CustomUpstream
            && let Ok(fku) = gst_video::UpstreamForceKeyUnitEvent::parse(&ev)
        {
            fku_times.push(fku.running_time);
        }
    }

    // End of the initial 2s fragment and an updated 4.5s end after the GAP
    assert_eq!(fku_times, vec![Some(2.seconds()), Some(4500.mseconds())]);

    h.push_event(gst::event::Eos::new());
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    while h.buffers_in_queue() > 0 {
        let buf = h.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            chunk_headers.push((buf.flags(), buf.pts().unwrap() - base_pts, buf.offset()));
        } else {
            media_pts.push(buf.pts().unwrap() - base_pts);
        }
    }

    // Fragment 1 (seq 1) before the GAP, fragment 2 (seq 2) after
    assert_eq!(media_pts.len(), 40);
    assert_eq!(
        chunk_headers,
        vec![
            (gst::BufferFlags::HEADER, gst::ClockTime::ZERO, 1),
            (
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT,
                500.mseconds(),
                1,
            ),
            (gst::BufferFlags::HEADER, 2500.mseconds(), 2),
            (
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT,
                3.seconds(),
                2,
            ),
        ]
    );
}

#[test]
fn test_eos_pending_gop_dts_lag() {
    init();

    let mut h = gst_check::Harness::new("cmafmux");
    h.element()
        .unwrap()
        .set_property("fragment-duration", 2.seconds());

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 320i32)
        .field("height", 240i32)
        .field("framerate", gst::Fraction::new(10, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    h.set_src_caps(caps);
    h.play();

    let base = 1.seconds();
    let frame_dur = 100.mseconds();
    let dts_lag = 2 * frame_dur;

    let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
    segment.set_start(base);
    segment.set_time(gst::ClockTime::ZERO);
    h.push_event(gst::event::Segment::new(&segment));

    // Three GOPs (1s, 1s, 0.2s) with DTS lagging behind PTS so all three stay queued until EOS
    for i in 0..22 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(base + i * frame_dur);
            buffer.set_dts(base + i * frame_dur - dts_lag);
            buffer.set_duration(frame_dur);
            if i != 0 && i != 10 && i != 20 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    assert_eq!(h.buffers_in_queue(), 0);
    h.push_event(gst::event::Eos::new());
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );

    let has_lmsg = |buf: &gst::BufferRef| {
        buf.map_readable()
            .unwrap()
            .as_slice()
            .windows(4)
            .any(|w| w == b"lmsg")
    };
    let mut frags = Vec::new();
    while h.buffers_in_queue() > 0 {
        let buf = h.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            assert_eq!(buf.flags(), gst::BufferFlags::HEADER);
            frags.push((
                buf.pts().unwrap(),
                buf.dts().unwrap(),
                buf.duration().unwrap(),
                has_lmsg(&buf),
                0usize,
            ));
        } else {
            frags.last_mut().unwrap().4 += 1;
        }
    }

    // EOS should split them into 2s and 0.2s fragments
    // and only the last one has lmsg flagged
    assert_eq!(
        frags,
        vec![
            (base, base - dts_lag, 2.seconds(), false, 20),
            (
                base + 2.seconds(),
                base + 2.seconds() - dts_lag,
                200.mseconds(),
                true,
                2,
            ),
        ]
    );
}

#[test]
fn test_eos_multi_stream_audio_overhang() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);
    h1.element()
        .unwrap()
        .set_property("fragment-duration", 2.seconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 320i32)
            .field("height", 240i32)
            .field("framerate", gst::Fraction::new(10, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 48000i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x11, 0x88, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    // 2.1s video (three GOPs: 1s, 1s, 0.1s) and 2.35s audio
    let v_dur = 100.mseconds();
    let a_dur = 50.mseconds();
    let mut a = 0;
    for v in 0..21 {
        let mut buf = gst::Buffer::with_size(1).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(v * v_dur);
            buf.set_dts(v * v_dur);
            buf.set_duration(v_dur);
            if v != 0 && v != 10 && v != 20 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(buf), Ok(gst::FlowSuccess::Ok));
        while a < 47 && (v == 20 || a * a_dur <= v * v_dur) {
            let mut buf = gst::Buffer::with_size(1).unwrap();
            {
                let buf = buf.get_mut().unwrap();
                buf.set_pts(a * a_dur);
                buf.set_duration(a_dur);
            }
            assert_eq!(h2.push(buf), Ok(gst::FlowSuccess::Ok));
            a += 1;
        }
    }

    assert_eq!(h1.buffers_in_queue(), 0);
    h2.push_event(gst::event::Eos::new());
    h1.push_event(gst::event::Eos::new());
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    let output_offset = (60 * 60 * 1000).seconds();
    let header = h1.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );

    let mut fragments = Vec::new();
    while h1.buffers_in_queue() > 0 {
        let buf = h1.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            fragments.push((
                buf.pts().unwrap() - output_offset,
                buf.duration().unwrap(),
                0usize,
            ));
        } else {
            fragments.last_mut().unwrap().2 += 1;
        }
    }

    // First fragment ends at 2s and the second one takes the tailing audio
    assert_eq!(
        fragments,
        vec![
            (gst::ClockTime::ZERO, 2.seconds(), 60),
            (2.seconds(), 350.mseconds(), 8),
        ]
    );
}

#[test]
fn test_eos_chunked_fragment_boundary() {
    init();

    let mut h = gst_check::Harness::new("cmafmux");
    let mux = h.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 1.seconds());

    let caps = gst::Caps::builder("video/x-h264")
        .field("width", 320i32)
        .field("height", 240i32)
        .field("framerate", gst::Fraction::new(10, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build();

    h.set_src_caps(caps);
    h.play();

    // Three GOPs (1s, 1s, 0.1s) so the second and third drain at EOS
    let frame_dur = 100.mseconds();
    for i in 0..21 {
        let mut buffer = gst::Buffer::with_size(1).unwrap();
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(i * frame_dur);
            buffer.set_dts(i * frame_dur);
            buffer.set_duration(frame_dur);
            if i != 0 && i != 10 && i != 20 {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buffer), Ok(gst::FlowSuccess::Ok));
    }

    h.push_event(gst::event::Eos::new());
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    let header = h.pull().unwrap();
    assert_eq!(
        header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );

    let has_lmsg = |buf: &gst::BufferRef| {
        buf.map_readable()
            .unwrap()
            .as_slice()
            .windows(4)
            .any(|w| w == b"lmsg")
    };
    let mut chunks = Vec::new();
    while h.buffers_in_queue() > 0 {
        let buf = h.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            chunks.push((
                buf.flags(),
                buf.pts().unwrap(),
                buf.offset(),
                has_lmsg(&buf),
                0usize,
            ));
        } else {
            chunks.last_mut().unwrap().4 += 1;
        }
    }

    // Two 1s chunks for fragment 1, then a new fragment 2 at 2s
    // and only the last one has lmsg flagged
    assert_eq!(
        chunks,
        vec![
            (gst::BufferFlags::HEADER, gst::ClockTime::ZERO, 1, false, 10),
            (
                gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT,
                1.seconds(),
                1,
                false,
                10,
            ),
            (gst::BufferFlags::HEADER, 2.seconds(), 2, true, 1),
        ]
    );
}

#[test]
fn test_chunked_extended_fragment_with_audio() {
    init();

    let mut h1 = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mut h2 = gst_check::Harness::with_element(&h1.element().unwrap(), Some("sink_1"), None);
    let mux = h1.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 300.mseconds());

    h1.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 320i32)
            .field("height", 240i32)
            .field("framerate", gst::Fraction::new(20, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h1.play();

    h2.set_src_caps(
        gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("channels", 1i32)
            .field("rate", 48000i32)
            .field("stream-format", "raw")
            .field("base-profile", "lc")
            .field("profile", "lc")
            .field("level", "2")
            .field(
                "codec_data",
                gst::Buffer::from_slice([0x11, 0x88, 0x56, 0xe5, 0x00]),
            )
            .build(),
    );
    h2.play();

    // Keyframes at 0s, 1.80s and 2.05s so fragment 1 ends at 2.05s
    // and audio drains up to 2.05s as well
    let dur = 50.mseconds();
    for i in 0..44u64 {
        let mut vbuf = gst::Buffer::with_size(1).unwrap();
        {
            let buf = vbuf.get_mut().unwrap();
            buf.set_pts(i * dur);
            buf.set_dts(i * dur);
            buf.set_duration(dur);
            if i != 0 && i != 36 && i != 41 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h1.push(vbuf), Ok(gst::FlowSuccess::Ok));

        let mut abuf = gst::Buffer::with_size(1).unwrap();
        {
            let buf = abuf.get_mut().unwrap();
            buf.set_pts(i * dur);
            buf.set_duration(dur);
        }
        assert_eq!(h2.push(abuf), Ok(gst::FlowSuccess::Ok));
    }

    h1.push_event(gst::event::Eos::new());
    h2.push_event(gst::event::Eos::new());
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h1.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    let init_header = h1.pull().unwrap();
    assert_eq!(
        init_header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    let base_pts = init_header.pts().unwrap();

    let mut chunks = Vec::new();
    while h1.buffers_in_queue() > 0 {
        let buf = h1.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            chunks.push((
                buf.flags(),
                buf.pts().unwrap() - base_pts,
                buf.duration().unwrap(),
                buf.offset(),
                0usize,
            ));
        } else {
            chunks.last_mut().unwrap().4 += 1;
        }
    }

    let chunk_flags = gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT;
    assert_eq!(
        chunks[6..],
        [
            (chunk_flags, 1800.mseconds(), 250.mseconds(), 1, 10),
            (
                gst::BufferFlags::HEADER,
                2050.mseconds(),
                150.mseconds(),
                2,
                6
            ),
        ]
    );
}

#[test]
fn test_chunked_keyframe_before_fragment_end() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 300.mseconds());

    h.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("width", 320i32)
            .field("height", 240i32)
            .field("framerate", gst::Fraction::new(20, 1))
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::with_size(1).unwrap())
            .build(),
    );
    h.play();

    // Keyframes at 0s, 1.95s and 3.0s so fragment 1 closes on the 1.95s keyframe
    let dur = 50.mseconds();
    for i in 0..64u64 {
        let mut buf = gst::Buffer::with_size(1).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(i * dur);
            buf.set_dts(i * dur);
            buf.set_duration(dur);
            if i != 0 && i != 39 && i != 60 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }

    h.push_event(gst::event::Eos::new());
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    let init_header = h.pull().unwrap();
    assert_eq!(
        init_header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    let base_pts = init_header.pts().unwrap();

    let mut fragment_starts = Vec::new();
    let mut data_buffers = 0usize;
    while h.buffers_in_queue() > 0 {
        let buf = h.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            if !buf.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                fragment_starts.push((buf.pts().unwrap() - base_pts, buf.offset()));
            }
        } else {
            data_buffers += 1;
        }
    }

    assert_eq!(data_buffers, 64);
    assert_eq!(
        fragment_starts,
        vec![(0.mseconds(), 1), (1950.mseconds(), 2)]
    );
}

#[test]
fn test_chunked_stretched_gop_starts_next_fragment_on_keyframe() {
    init();

    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 300.mseconds());

    // We test two GOPs sitting in the same chunk below, so let's use VP9 to have
    // each GOP close as soon as the next keyframe arrives (no B-frame delay)
    h.set_src_caps(
        gst::Caps::builder("video/x-vp9")
            .field("width", 320i32)
            .field("height", 240i32)
            .field("framerate", gst::Fraction::new(10, 1))
            .field("profile", "0")
            .field("chroma-format", "4:2:0")
            .field("bit-depth-luma", 8u32)
            .field("bit-depth-chroma", 8u32)
            .field("colorimetry", "bt709")
            .build(),
    );
    h.play();

    // Chunk 1 is a normal 0..0.3s GOP. The next chunk (0.3..0.6s) has two GOPs:
    // 0.3..0.4s and a stretched 0.4..3.0s, so fragment 1 should close at 0.4s
    // and fragment 2 at 3.0s. After that, the 3.0..6.0s GOP has a delta frame
    // at 5.5s, so fragment 3 should wait and only close on the 6.0s keyframe.
    let dur = 100.mseconds();
    let video_frames = [
        (0u64, false),
        (1, true),
        (2, true),
        (3, false),
        (4, false),
        (30, false),
        (55, true),
        (60, false),
        (61, true),
    ];
    for (idx, delta) in video_frames {
        let mut buf = gst::Buffer::with_size(1).unwrap();
        {
            let buf = buf.get_mut().unwrap();
            buf.set_pts(idx * dur);
            buf.set_duration(dur);
            if delta {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }

    let init_header = h.pull().unwrap();
    assert_eq!(
        init_header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    let base_pts = init_header.pts().unwrap();

    let mut chunks = Vec::new();
    let mut push_buf = |buf: gst::Buffer| {
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            chunks.push((
                buf.flags(),
                buf.pts().unwrap() - base_pts,
                buf.duration().unwrap(),
                buf.offset(),
                0usize,
            ));
        } else {
            chunks.last_mut().unwrap().4 += 1;
        }
    };

    // Pull the first 3 fragments before sending EOS
    for _ in 0..12 {
        push_buf(h.pull().unwrap());
    }

    h.push_event(gst::event::Eos::new());
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::StreamStart);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Caps);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Segment);
    let ev = h.pull_event().unwrap();
    assert_eq!(ev.type_(), gst::EventType::Eos);

    while h.buffers_in_queue() > 0 {
        push_buf(h.pull().unwrap());
    }

    let chunk_flags = gst::BufferFlags::HEADER | gst::BufferFlags::DELTA_UNIT;
    assert_eq!(
        chunks,
        vec![
            (gst::BufferFlags::HEADER, 0.mseconds(), 300.mseconds(), 1, 3),
            (chunk_flags, 300.mseconds(), 100.mseconds(), 1, 1),
            (
                gst::BufferFlags::HEADER,
                400.mseconds(),
                2600.mseconds(),
                2,
                1
            ),
            (
                gst::BufferFlags::HEADER,
                3000.mseconds(),
                2500.mseconds(),
                3,
                1
            ),
            (chunk_flags, 5500.mseconds(), 500.mseconds(), 3, 1),
            (
                gst::BufferFlags::HEADER,
                6000.mseconds(),
                200.mseconds(),
                4,
                2
            ),
        ]
    );
}

fn h264_test_caps(fps_num: i32) -> gst::Caps {
    gst::Caps::builder("video/x-h264")
        .field("width", 320i32)
        .field("height", 240i32)
        .field("framerate", gst::Fraction::new(fps_num, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::with_size(1).unwrap())
        .build()
}

fn aac_test_caps(channels: i32) -> gst::Caps {
    let codec_data: [u8; 5] = if channels == 1 {
        [0x11, 0x88, 0x56, 0xe5, 0x00]
    } else {
        [0x11, 0x90, 0x56, 0xe5, 0x00]
    };
    gst::Caps::builder("audio/mpeg")
        .field("mpegversion", 4i32)
        .field("stream-format", "raw")
        .field("base-profile", "lc")
        .field("profile", "lc")
        .field("level", "2")
        .field("rate", 48_000i32)
        .field("channels", channels)
        .field("codec_data", gst::Buffer::from_slice(codec_data))
        .build()
}

fn push_interleaved(
    h_vid: &mut gst_check::Harness,
    vid_bufs: Vec<(gst::ClockTime, gst::Buffer)>,
    h_aud: &mut gst_check::Harness,
    aud_bufs: Vec<(gst::ClockTime, gst::Buffer)>,
    _video_eos_early: bool,
) {
    std::thread::scope(|s| {
        s.spawn(|| {
            for (_, b) in vid_bufs {
                assert_eq!(h_vid.push(b), Ok(gst::FlowSuccess::Ok));
            }
            h_vid.push_event(gst::event::Eos::new());
        });
        s.spawn(|| {
            for (_, b) in aud_bufs {
                assert_eq!(h_aud.push(b), Ok(gst::FlowSuccess::Ok));
            }
            h_aud.push_event(gst::event::Eos::new());
        });
    });
}

/// Tag video samples with `0x5600_0000 | id` and audio samples with `0x4100_0000 | id`
/// so multi-stream output buffers can be unambiguously matched back to their input IDs.
const VIDEO_TAG: u32 = 0x5600_0000;
const AUDIO_TAG: u32 = 0x4100_0000;

fn make_tagged_video_buf(
    id: u32,
    pts: gst::ClockTime,
    dts: Option<gst::ClockTime>,
    dur: Option<gst::ClockTime>,
    is_kf: bool,
) -> gst::Buffer {
    let mut buf = gst::Buffer::from_mut_slice((VIDEO_TAG | id).to_be_bytes());
    {
        let b = buf.get_mut().unwrap();
        b.set_pts(pts);
        if let Some(dts) = dts {
            b.set_dts(dts);
        }
        if let Some(dur) = dur {
            b.set_duration(dur);
        }
        if !is_kf {
            b.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
    }
    buf
}

fn make_tagged_audio_buf(id: u32, pts: gst::ClockTime, dur: gst::ClockTime) -> gst::Buffer {
    let mut buf = gst::Buffer::from_mut_slice((AUDIO_TAG | id).to_be_bytes());
    {
        let b = buf.get_mut().unwrap();
        b.set_pts(pts);
        b.set_dts(pts);
        b.set_duration(dur);
    }
    buf
}

#[derive(Debug)]
struct ChunkedRunResult {
    /// For each fragment: (fragment_start_pts_rel, sequence_number, first_video_sample_id)
    fragments: Vec<(gst::ClockTime, u64, Option<u32>)>,
    /// All video sample IDs emitted in order
    video_ids: Vec<u32>,
    /// All audio sample IDs emitted in order
    audio_ids: Vec<u32>,
}

fn collect_chunked_output(h: &mut gst_check::Harness) -> ChunkedRunResult {
    while let Ok(ev) = h.pull_event() {
        if ev.type_() == gst::EventType::Eos {
            break;
        }
    }

    let init_header = h.pull().expect("expected init header");
    assert_eq!(
        init_header.flags(),
        gst::BufferFlags::HEADER | gst::BufferFlags::DISCONT
    );
    let base_pts = init_header.pts().unwrap();

    let mut fragments: Vec<(gst::ClockTime, u64, Option<u32>)> = Vec::new();
    let mut video_ids = Vec::new();
    let mut audio_ids = Vec::new();

    while h.buffers_in_queue() > 0 {
        let buf = h.pull().unwrap();
        if buf.flags().contains(gst::BufferFlags::HEADER) {
            if !buf.flags().contains(gst::BufferFlags::DELTA_UNIT)
                && !buf.flags().contains(gst::BufferFlags::DISCONT)
            {
                fragments.push((
                    buf.pts().unwrap().saturating_sub(base_pts),
                    buf.offset(),
                    None,
                ));
            }
        } else {
            let map = buf.map_readable().unwrap();
            if map.len() == 4 {
                let raw = u32::from_be_bytes(map.as_slice().try_into().unwrap());
                if (raw & 0xFF00_0000) == VIDEO_TAG {
                    let id = raw & 0x00FF_FFFF;
                    video_ids.push(id);
                    if let Some(frag) = fragments.last_mut()
                        && frag.2.is_none()
                    {
                        frag.2 = Some(id);
                    }
                } else if (raw & 0xFF00_0000) == AUDIO_TAG {
                    audio_ids.push(raw & 0x00FF_FFFF);
                }
            }
        }
    }

    ChunkedRunResult {
        fragments,
        video_ids,
        audio_ids,
    }
}

#[test]
fn test_chunked_overlapping_duration_long_gop_starts_fragment_on_keyframe() {
    init();

    // Production F1 repro: 2.1s GOP (~150ms frames), 100ms chunks, 2.0s fragments,
    // testing 1ns, 10ms, and 70ms declared-duration overlap on the pre-keyframe delta.
    for overlap_ns in [1u64, 10_000_000, 70_000_000] {
        let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
        let mux = h.element().unwrap();
        mux.set_property("fragment-duration", 2.seconds());
        mux.set_property("chunk-duration", 100.mseconds());
        h.set_src_caps(h264_test_caps(15));
        h.play();

        let frames: Vec<(u64, u64, bool)> = vec![
            (0, 150_000_000, true),
            (150, 150_000_000, false),
            (300, 150_000_000, false),
            (450, 150_000_000, false),
            (600, 150_000_000, false),
            (750, 150_000_000, false),
            (900, 150_000_000, false),
            (1050, 150_000_000, false),
            (1200, 150_000_000, false),
            (1350, 150_000_000, false),
            (1500, 150_000_000, false),
            (1650, 150_000_000, false),
            (1800, 70_000_000, false),
            (1870, 150_000_000, false),
            (2020, 80_000_000 + overlap_ns, false),
            (2100, 150_000_000, true),
            (2250, 150_000_000, false),
            (2400, 150_000_000, false),
            (2550, 150_000_000, false),
        ];

        for (idx, &(pts_ms, dur_ns, is_kf)) in frames.iter().enumerate() {
            let pts = pts_ms.mseconds();
            let buf = make_tagged_video_buf(
                idx as u32,
                pts,
                Some(pts),
                Some(gst::ClockTime::from_nseconds(dur_ns)),
                is_kf,
            );
            assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
        }
        h.push_event(gst::event::Eos::new());

        let out = collect_chunked_output(&mut h);
        assert_eq!(
            out.video_ids,
            (0..frames.len() as u32).collect::<Vec<_>>(),
            "overlap_ns={overlap_ns}"
        );
        assert_eq!(
            out.fragments,
            vec![(0.mseconds(), 1, Some(0)), (2100.mseconds(), 2, Some(15))],
            "overlap_ns={overlap_ns}"
        );
    }
}

#[test]
fn test_chunked_late_video_with_aac_preserves_keyframe_fragment_start() {
    init();

    // Codex Astra §1.2: AAC starts at 90ms and drives fragments; video's first GOP starts at
    // K2100 (> fragment_end 2090ms). AAC closes fragment 1 without eating K2100 into fragment 1.
    let mut h_vid = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h_vid.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());

    let mut h_aud = gst_check::Harness::with_element(&mux, Some("sink_1"), None);
    h_vid.set_src_caps(h264_test_caps(7));
    h_aud.set_src_caps(aac_test_caps(1));
    h_vid.play();
    h_aud.play();

    let vid_bufs: Vec<_> = [2100u64, 2250, 2400, 2550]
        .iter()
        .enumerate()
        .map(|(i, pts_ms)| {
            let pts = pts_ms.mseconds();
            (
                pts,
                make_tagged_video_buf(i as u32, pts, Some(pts), Some(150.mseconds()), i == 0),
            )
        })
        .collect();
    let aud_bufs: Vec<_> = (0u64..125)
        .map(|k| {
            let pts =
                90.mseconds() + gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
            let next = 90.mseconds()
                + gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
            (pts, make_tagged_audio_buf(k as u32, pts, next - pts))
        })
        .collect();

    push_interleaved(&mut h_vid, vid_bufs, &mut h_aud, aud_bufs, false);

    let out = collect_chunked_output(&mut h_vid);
    assert_eq!(out.video_ids, vec![0, 1, 2, 3]);
    assert_eq!(out.audio_ids.len(), 125);
    // Every fragment that contains video must start on keyframe id 0
    for (pts, seq, first_vid) in &out.fragments {
        if let Some(vid_id) = first_vid {
            assert_eq!(
                *vid_id, 0,
                "fragment seq={seq} at {pts} started on non-keyframe video id={vid_id}: {:?}",
                out.fragments
            );
        }
    }
}

#[test]
fn test_chunked_audio_requested_before_video_starts_fragments_on_keyframes() {
    init();

    // Audio pad requested as sink_0 before video pad sink_1 (video is still sorted first internally).
    let mut h_aud = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h_aud.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());

    let mut h_vid = gst_check::Harness::with_element(&mux, Some("sink_1"), None);
    h_aud.set_src_caps(aac_test_caps(1));
    h_vid.set_src_caps(h264_test_caps(7));
    h_aud.play();
    h_vid.play();

    let mut keyframe_ids = std::collections::HashSet::new();
    let vid_bufs: Vec<_> = (0u32..45)
        .map(|i| {
            let is_kf = i % 14 == 0; // 2.1s GOP at 150ms/frame
            if is_kf {
                keyframe_ids.insert(i);
            }
            let pts = (i as u64 * 150).mseconds();
            (
                pts,
                make_tagged_video_buf(i, pts, Some(pts), Some(150.mseconds()), is_kf),
            )
        })
        .collect();
    let aud_bufs: Vec<_> = (0u64..320)
        .map(|k| {
            let pts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
            let next = gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
            (pts, make_tagged_audio_buf(k as u32, pts, next - pts))
        })
        .collect();

    push_interleaved(&mut h_vid, vid_bufs, &mut h_aud, aud_bufs, false);

    let out = collect_chunked_output(&mut h_aud);
    assert_eq!(out.video_ids, (0..45u32).collect::<Vec<_>>());
    for (pts, seq, first_vid) in &out.fragments {
        if let Some(vid_id) = first_vid {
            assert!(
                keyframe_ids.contains(vid_id),
                "fragment seq={seq} at {pts} started on non-keyframe video id={vid_id}: {:?}",
                out.fragments
            );
        }
    }
}

#[test]
fn test_chunked_partial_eos_video_before_audio_starts_fragments_on_keyframes() {
    init();

    // Clip streaming F3: video finishes & sends EOS before audio while still having queued GOPs.
    let mut h_vid = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h_vid.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());

    let mut h_aud = gst_check::Harness::with_element(&mux, Some("sink_1"), None);
    h_vid.set_src_caps(h264_test_caps(7));
    h_aud.set_src_caps(aac_test_caps(1));
    h_vid.play();
    h_aud.play();

    let mut keyframe_ids = std::collections::HashSet::new();
    let vid_bufs: Vec<_> = (0u32..32)
        .map(|i| {
            let is_kf = i % 14 == 0; // keyframes at 0, 2100, 4200ms
            if is_kf {
                keyframe_ids.insert(i);
            }
            let pts = (i as u64 * 150).mseconds();
            (
                pts,
                make_tagged_video_buf(i, pts, Some(pts), Some(150.mseconds()), is_kf),
            )
        })
        .collect();
    let aud_bufs: Vec<_> = (0u64..280)
        .map(|k| {
            let pts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
            let next = gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
            (pts, make_tagged_audio_buf(k as u32, pts, next - pts))
        })
        .collect();

    push_interleaved(&mut h_vid, vid_bufs, &mut h_aud, aud_bufs, true);

    let out = collect_chunked_output(&mut h_vid);
    assert_eq!(out.video_ids, (0..32u32).collect::<Vec<_>>());
    for (pts, seq, first_vid) in &out.fragments {
        if let Some(vid_id) = first_vid {
            assert!(
                keyframe_ids.contains(vid_id),
                "fragment seq={seq} at {pts} started on non-keyframe video id={vid_id}: {:?}",
                out.fragments
            );
        }
    }
}

#[test]
fn test_chunked_reordered_bframes_start_and_split_no_stall() {
    init();

    // Codex Astra §2.1 & §2.7: first keyframe has PTS=120ms > chunk_duration=100ms while
    // reordered B-frames have PTS=0,40,80ms. Must not stall, must preserve all frames, and
    // fragments must start on keyframes.
    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());
    h.set_src_caps(h264_test_caps(25));
    h.play();

    // Closed GOPs of 52 frames (2.08s) with 3-B-frame pyramid, decode order:
    // I(120), B(0), B(40), B(80), P(280), B(160), B(200), B(240), ...
    let mut keyframe_ids = std::collections::HashSet::new();
    let mut id = 0u32;
    let mut dts_ms = 0u64;
    for gop in 0u64..2 {
        let gop_base = gop * 2080;
        for group in 0u64..13 {
            let group_base = gop_base + group * 160;
            let pts_order = [
                (group_base + 120, group == 0),
                (group_base, false),
                (group_base + 40, false),
                (group_base + 80, false),
            ];
            for (pts_ms, is_kf) in pts_order {
                if is_kf {
                    keyframe_ids.insert(id);
                }
                let buf = make_tagged_video_buf(
                    id,
                    pts_ms.mseconds(),
                    Some(dts_ms.mseconds()),
                    Some(40.mseconds()),
                    is_kf,
                );
                assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
                id += 1;
                dts_ms += 40;
            }
        }
    }
    h.push_event(gst::event::Eos::new());

    let out = collect_chunked_output(&mut h);
    assert_eq!(out.video_ids, (0..id).collect::<Vec<_>>());
    assert!(out.fragments.len() >= 2);
    for (pts, seq, first_vid) in &out.fragments {
        let vid_id = first_vid.expect("fragment should contain video");
        assert!(
            keyframe_ids.contains(&vid_id),
            "fragment seq={seq} at {pts} started on non-keyframe video id={vid_id}: {:?}",
            out.fragments
        );
    }
}

#[test]
fn test_chunked_flush_restarts_cleanly() {
    init();

    // Codex Astra §2.3: flushing after output must clear earliest_pts so subsequent frames flow.
    let mut h = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());
    h.set_src_caps(h264_test_caps(10));
    h.play();

    for i in 0u32..5 {
        let pts = (i as u64 * 100).mseconds();
        assert_eq!(
            h.push(make_tagged_video_buf(
                i,
                pts,
                Some(pts),
                Some(100.mseconds()),
                i == 0
            )),
            Ok(gst::FlowSuccess::Ok)
        );
    }
    // Wait for at least one pre-flush output buffer from the aggregator task thread
    let _ = h.pull().unwrap();

    h.push_event(gst::event::FlushStart::new());
    h.push_event(gst::event::FlushStop::new(true));
    // Discard any pre-flush buffers already queued on the harness sink pad before pushing new data
    while h.buffers_in_queue() > 0 {
        let _ = h.pull().unwrap();
    }
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    h.push_event(gst::event::Segment::new(&segment));

    for i in 0u32..6 {
        let pts = (i as u64 * 100).mseconds();
        assert_eq!(
            h.push(make_tagged_video_buf(
                100 + i,
                pts,
                Some(pts),
                Some(100.mseconds()),
                i == 0
            )),
            Ok(gst::FlowSuccess::Ok)
        );
    }
    h.push_event(gst::event::Eos::new());

    let mut post_flush_ids = Vec::new();
    while let Ok(ev) = h.pull_event() {
        if ev.type_() == gst::EventType::Eos {
            break;
        }
    }
    while h.buffers_in_queue() > 0 {
        let buf = h.pull().unwrap();
        if !buf.flags().contains(gst::BufferFlags::HEADER) {
            let map = buf.map_readable().unwrap();
            if map.len() == 4 {
                let raw = u32::from_be_bytes(map.as_slice().try_into().unwrap());
                if (raw & 0xFF00_0000) == VIDEO_TAG {
                    post_flush_ids.push(raw & 0x00FF_FFFF);
                }
            }
        }
    }
    assert_eq!(post_flush_ids, (100..106u32).collect::<Vec<_>>());
}

#[test]
fn test_chunked_audio_caps_change_mid_video_gop_no_video_drop() {
    init();

    // Opus F6 / Astra §2.4: audio caps change mid-video-GOP with header-update-mode=caps must not
    // drop subsequent video delta frames in the same GOP.
    let mut h_vid = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h_vid.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());
    mux.set_property_from_str("header-update-mode", "caps");

    let mut h_aud = gst_check::Harness::with_element(&mux, Some("sink_1"), None);
    h_vid.set_src_caps(h264_test_caps(10));
    h_aud.set_src_caps(aac_test_caps(1));
    h_vid.play();
    h_aud.play();

    // Push video and audio on separate threads (matching GstAggregator's multi-pad model),
    // changing audio caps from 1ch to 2ch at ~500ms (mid-video-GOP).
    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 0u32..15 {
                let pts = (i as u64 * 100).mseconds();
                assert_eq!(
                    h_vid.push(make_tagged_video_buf(
                        i,
                        pts,
                        Some(pts),
                        Some(100.mseconds()),
                        i == 0 || i == 10
                    )),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_vid.push_event(gst::event::Eos::new());
        });
        s.spawn(|| {
            for k in 0u64..70 {
                if k == 24 {
                    h_aud.set_src_caps(aac_test_caps(2));
                }
                let apts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
                let anext = gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
                assert_eq!(
                    h_aud.push(make_tagged_audio_buf(k as u32, apts, anext - apts)),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_aud.push_event(gst::event::Eos::new());
        });
    });

    let out = collect_chunked_output(&mut h_vid);
    assert_eq!(
        out.video_ids,
        (0..15u32).collect::<Vec<_>>(),
        "video delta frames should not be dropped after mid-GOP audio caps change"
    );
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

fn run_randomized_chunked_fuzz(num_cases: u64, base_seed: u64) {
    init();

    let fmp4mux_errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let errors_clone = std::sync::Arc::clone(&fmp4mux_errors);
    let _log_guard =
        gst::log::add_log_function(move |cat, level, _file, _func, _line, obj, msg| {
            if level == gst::DebugLevel::Error
                && cat.name() == "fmp4mux"
                && obj.is_some_and(|o| {
                    let s = format!("{o:?}");
                    s.contains("fuzz_mux_")
                })
                && let Some(text) = msg.get()
            {
                errors_clone.lock().unwrap().push(text.to_string());
            }
        });

    for case in 0..num_cases {
        let mut rng = SplitMix64(base_seed.wrapping_add(case.wrapping_mul(0x517cc1b727220a95)));
        let chunk_dur_ms = [50u64, 100, 200, 300][rng.range(0, 3) as usize];
        let frag_dur_ms = [1000u64, 2000, 3000][rng.range(0, 2) as usize];
        let base_interval_ms = [33u64, 50, 66, 100, 150, 200, 350][rng.range(0, 6) as usize];
        let gop_frames = rng.range(3, 35) as u32;
        let num_gops = rng.range(2, 4) as u32;
        let with_audio = rng.range(0, 1) == 1;
        let audio_first = with_audio && rng.range(0, 1) == 1;
        let video_eos_early = with_audio && rng.range(0, 1) == 1;
        let dur_mode = rng.range(0, 3); // 0=exact, 1=overlap(+1..+80ms), 2=short(50%), 3=none
        let jitter_max = rng.range(0, (base_interval_ms / 2).min(40));

        let mux = gst::ElementFactory::make("isofmp4mux")
            .name(format!("fuzz_mux_{case}"))
            .build()
            .unwrap();
        mux.set_property("fragment-duration", frag_dur_ms.mseconds());
        mux.set_property("chunk-duration", chunk_dur_ms.mseconds());
        let mut h_primary = gst_check::Harness::with_element(&mux, Some("sink_0"), Some("src"));

        let mut h_secondary = if with_audio {
            Some(gst_check::Harness::with_element(&mux, Some("sink_1"), None))
        } else {
            None
        };

        if audio_first {
            h_primary.set_src_caps(aac_test_caps(1));
            h_secondary
                .as_mut()
                .unwrap()
                .set_src_caps(h264_test_caps(15));
        } else {
            h_primary.set_src_caps(h264_test_caps(15));
            if let Some(h_aud) = h_secondary.as_mut() {
                h_aud.set_src_caps(aac_test_caps(1));
            }
        }
        h_primary.play();
        if let Some(h_sec) = h_secondary.as_mut() {
            h_sec.play();
        }

        let total_frames = gop_frames * num_gops;
        let mut pts_ms = rng.range(0, 50);
        let mut video_pts = Vec::with_capacity(total_frames as usize);
        let mut keyframe_ids = std::collections::HashSet::new();
        for i in 0..total_frames {
            if i % gop_frames == 0 {
                keyframe_ids.insert(i);
            }
            video_pts.push(pts_ms);
            let step =
                base_interval_ms.saturating_sub(jitter_max).max(10) + rng.range(0, jitter_max * 2);
            pts_ms += step;
        }
        let video_end_ms = pts_ms;

        let vid_bufs: Vec<_> = video_pts
            .iter()
            .enumerate()
            .map(|(i, &p_ms)| {
                let next_ms = video_pts.get(i + 1).copied().unwrap_or(video_end_ms);
                let actual = next_ms.saturating_sub(p_ms).max(1);
                let dur = match dur_mode {
                    0 => Some(actual.mseconds()),
                    1 => Some((actual + rng.range(1, 80)).mseconds()),
                    2 => Some((actual / 2).max(1).mseconds()),
                    _ => None,
                };
                let p = p_ms.mseconds();
                (
                    p,
                    make_tagged_video_buf(
                        i as u32,
                        p,
                        Some(p),
                        dur,
                        keyframe_ids.contains(&(i as u32)),
                    ),
                )
            })
            .collect();

        let audio_total_ms = video_end_ms + if video_eos_early { 1000 } else { 0 };
        let audio_frames = ((audio_total_ms * 48) / 1024 + 2) as u64;
        let aud_bufs: Vec<_> = if with_audio {
            (0..audio_frames)
                .map(|k| {
                    let pts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
                    let next =
                        gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
                    (pts, make_tagged_audio_buf(k as u32, pts, next - pts))
                })
                .collect()
        } else {
            Vec::new()
        };

        if audio_first {
            let h_vid = h_secondary.as_mut().unwrap();
            push_interleaved(h_vid, vid_bufs, &mut h_primary, aud_bufs, video_eos_early);
        } else if let Some(h_aud) = h_secondary.as_mut() {
            push_interleaved(&mut h_primary, vid_bufs, h_aud, aud_bufs, video_eos_early);
        } else {
            for (_, b) in vid_bufs {
                assert_eq!(h_primary.push(b), Ok(gst::FlowSuccess::Ok));
            }
            h_primary.push_event(gst::event::Eos::new());
        }

        let out = collect_chunked_output(&mut h_primary);
        assert_eq!(
            out.video_ids,
            (0..total_frames).collect::<Vec<_>>(),
            "case={case} sample loss/dup (chunk={chunk_dur_ms} frag={frag_dur_ms} interval={base_interval_ms} gop={gop_frames} audio={with_audio} audio_first={audio_first} early_eos={video_eos_early} dur_mode={dur_mode})"
        );
        for (idx, (pts, seq, first_vid)) in out.fragments.iter().enumerate() {
            assert_eq!(
                *seq,
                (idx as u64) + 1,
                "case={case} non-monotonic seq at idx={idx}: {:?}",
                out.fragments
            );
            if let Some(vid_id) = first_vid {
                assert!(
                    keyframe_ids.contains(vid_id),
                    "case={case} fragment seq={seq} at {pts} started on NON-KEYFRAME video id={vid_id} (chunk={chunk_dur_ms} frag={frag_dur_ms} interval={base_interval_ms} gop={gop_frames} audio={with_audio} audio_first={audio_first} early_eos={video_eos_early} dur_mode={dur_mode}) fragments={:?}",
                    out.fragments
                );
            }
        }
    }

    let errors = fmp4mux_errors.lock().unwrap();
    assert!(
        errors.is_empty(),
        "unexpected fmp4mux ERROR logs during fuzzing: {:?}",
        &*errors
    );
}

#[test]
fn test_manual_double_split_before_eos_emits_all_samples() {
    init();

    let mux = gst::ElementFactory::make("isofmp4mux")
        .property("manual-split", true)
        .build()
        .unwrap();

    let mut h = gst_check::Harness::with_element(&mux, Some("sink_0"), Some("src"));
    h.play();
    h.set_src_caps(
        gst::Caps::builder("video/x-h264")
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .field("framerate", gst::Fraction::new(10, 1))
            .field("codec_data", gst::Buffer::from_slice([0u8; 4]))
            .build(),
    );

    for i in 0..3u64 {
        if i == 2 {
            for _ in 0..2 {
                h.push_event(
                    gst::event::CustomDownstream::builder(
                        gst::Structure::builder("FMP4MuxSplitNow").build(),
                    )
                    .build(),
                );
            }
        }
        let mut buf = gst::Buffer::from_mut_slice(vec![(i + 1) as u8; 16]);
        {
            let b = buf.get_mut().unwrap();
            b.set_pts(gst::ClockTime::from_mseconds(i * 100));
            b.set_dts(gst::ClockTime::from_mseconds(i * 100));
            b.set_duration(gst::ClockTime::from_mseconds(100));
            if i == 1 {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
    }
    assert!(h.push_event(gst::event::Eos::new()));
    loop {
        let ev = h.pull_event().unwrap();
        if ev.type_() == gst::EventType::Eos {
            break;
        }
    }

    let mut payload_ids = Vec::new();
    while let Some(buf) = h.try_pull() {
        if !buf.flags().contains(gst::BufferFlags::HEADER) {
            let map = buf.map_readable().unwrap();
            payload_ids.push(map[0]);
        }
    }

    assert_eq!(
        payload_ids,
        vec![1, 2, 3],
        "double FMP4MuxSplitNow before EOS must still emit trailing I2"
    );
}

#[test]
fn test_chunked_multi_video_different_gops_no_delta_fragment_starts() {
    init();

    let mux = gst::ElementFactory::make("isofmp4mux")
        .property("fragment-duration", 2.seconds())
        .property("chunk-duration", 500.mseconds())
        .build()
        .unwrap();

    let mut h_a = gst_check::Harness::with_element(&mux, Some("sink_0"), Some("src"));
    let mut h_b = gst_check::Harness::with_element(&mux, Some("sink_1"), None);

    let caps = gst::Caps::builder("video/x-h264")
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("width", 1920i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(10, 1))
        .field("codec_data", gst::Buffer::from_slice([0u8; 4]))
        .build();
    h_a.set_src_caps(caps.clone());
    h_b.set_src_caps(caps);

    // Track A: 2s GOPs (every 20 frames); Track B: 3s GOPs (every 30 frames).
    for i in 0..60u64 {
        let pts = gst::ClockTime::from_mseconds(i * 100);
        let mut ba = gst::Buffer::from_mut_slice(vec![0xA0, i as u8, 0, 0]);
        {
            let b = ba.get_mut().unwrap();
            b.set_pts(pts);
            b.set_dts(pts);
            b.set_duration(100.mseconds());
            if i % 20 != 0 {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h_a.push(ba), Ok(gst::FlowSuccess::Ok));

        let mut bb = gst::Buffer::from_mut_slice(vec![0xB0, i as u8, 0, 0]);
        {
            let b = bb.get_mut().unwrap();
            b.set_pts(pts);
            b.set_dts(pts);
            b.set_duration(100.mseconds());
            if i % 30 != 0 {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        assert_eq!(h_b.push(bb), Ok(gst::FlowSuccess::Ok));
    }
    assert!(h_a.push_event(gst::event::Eos::new()));
    assert!(h_b.push_event(gst::event::Eos::new()));
    loop {
        let ev = h_a.pull_event().unwrap();
        if ev.type_() == gst::EventType::Eos {
            break;
        }
    }

    let mut track_a_ids = Vec::new();
    let mut track_b_ids = Vec::new();
    let mut at_independent_frag_start = false;
    let mut seen_a_in_frag = false;
    let mut seen_b_in_frag = false;

    while let Some(buf) = h_a.try_pull() {
        let flags = buf.flags();
        if flags.contains(gst::BufferFlags::HEADER) {
            if !flags.contains(gst::BufferFlags::DISCONT)
                && !flags.contains(gst::BufferFlags::DELTA_UNIT)
            {
                at_independent_frag_start = true;
                seen_a_in_frag = false;
                seen_b_in_frag = false;
            } else {
                at_independent_frag_start = false;
            }
            continue;
        }
        let map = buf.map_readable().unwrap();
        if map[0] == 0xA0 {
            let idx = map[1];
            if at_independent_frag_start && !seen_a_in_frag {
                assert_eq!(idx % 20, 0, "Track A fragment started on delta frame {idx}");
                seen_a_in_frag = true;
            }
            track_a_ids.push(idx);
        } else if map[0] == 0xB0 {
            let idx = map[1];
            if at_independent_frag_start && !seen_b_in_frag {
                assert_eq!(idx % 30, 0, "Track B fragment started on delta frame {idx}");
                seen_b_in_frag = true;
            }
            track_b_ids.push(idx);
        }
    }

    assert_eq!(track_a_ids, (0..60u8).collect::<Vec<_>>());
    assert_eq!(track_b_ids, (0..60u8).collect::<Vec<_>>());
}

#[test]
fn test_zero_duration_properties_rejected() {
    init();

    let mux = gst::ElementFactory::make("isofmp4mux").build().unwrap();
    let frag_pspec = mux
        .find_property("fragment-duration")
        .unwrap()
        .downcast::<gst::glib::ParamSpecUInt64>()
        .unwrap();
    let chunk_pspec = mux
        .find_property("chunk-duration")
        .unwrap()
        .downcast::<gst::glib::ParamSpecUInt64>()
        .unwrap();
    assert_eq!(frag_pspec.minimum(), 1);
    assert_eq!(chunk_pspec.minimum(), 1);
}

#[test]
fn test_chunked_randomized_invariants_ci() {
    run_randomized_chunked_fuzz(300, 0xC04A_0001);
}

#[test]
#[ignore]
fn test_chunked_randomized_invariants_soak_10k() {
    run_randomized_chunked_fuzz(10_000, 0xC04A_BEEF);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WireSample {
    decode_tick: u64,
    composition_tick: i64,
    duration_ticks: u64,
    size: u32,
}

#[derive(Debug)]
struct WireOracleResult {
    per_track_samples: std::collections::BTreeMap<u32, Vec<WireSample>>,
    trun_versions: std::collections::BTreeMap<u32, Vec<u8>>,
    tfdt_discontinuities: usize,
    moof_count: usize,
}

fn parse_isobmff_wire_oracle(bytes: &[u8]) -> WireOracleResult {
    let mut per_track_samples: std::collections::BTreeMap<u32, Vec<WireSample>> =
        std::collections::BTreeMap::new();
    let mut trun_versions: std::collections::BTreeMap<u32, Vec<u8>> =
        std::collections::BTreeMap::new();
    let mut expected_tfdt: std::collections::BTreeMap<u32, u64> = std::collections::BTreeMap::new();
    let mut tfdt_discontinuities = 0usize;
    let mut moof_count = 0usize;

    let read_u32 = |b: &[u8], off: usize| -> u32 {
        u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    };
    let read_i32 = |b: &[u8], off: usize| -> i32 {
        i32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    };
    let read_u64 = |b: &[u8], off: usize| -> u64 {
        u64::from_be_bytes([
            b[off],
            b[off + 1],
            b[off + 2],
            b[off + 3],
            b[off + 4],
            b[off + 5],
            b[off + 6],
            b[off + 7],
        ])
    };

    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        let size32 = read_u32(bytes, pos) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let (hdr_len, box_len) = if size32 == 1 {
            (16, read_u64(bytes, pos + 8) as usize)
        } else if size32 == 0 {
            (8, bytes.len() - pos)
        } else {
            (8, size32)
        };
        assert!(
            box_len >= hdr_len && pos + box_len <= bytes.len(),
            "Invalid top-level box {:?} size {} at {}",
            std::str::from_utf8(kind),
            box_len,
            pos
        );
        let payload = &bytes[pos + hdr_len..pos + box_len];

        if kind == b"moof" {
            moof_count += 1;
            let mut mpos = 0usize;
            while mpos + 8 <= payload.len() {
                let msize = read_u32(payload, mpos) as usize;
                let mkind = &payload[mpos + 4..mpos + 8];
                let mbody = &payload[mpos + 8..mpos + msize];
                if mkind == b"traf" {
                    let mut track_id = 0u32;
                    let mut default_dur = 0u32;
                    let mut default_size = 0u32;
                    let mut cur_decode: Option<u64> = None;

                    let mut tpos = 0usize;
                    while tpos + 8 <= mbody.len() {
                        let tsize = read_u32(mbody, tpos) as usize;
                        let tkind = &mbody[tpos + 4..tpos + 8];
                        let tbody = &mbody[tpos + 8..tpos + tsize];
                        match tkind {
                            b"tfhd" => {
                                let flags = read_u32(tbody, 0) & 0x00ff_ffff;
                                track_id = read_u32(tbody, 4);
                                let mut f = 8usize;
                                if flags & 0x000001 != 0 {
                                    f += 8;
                                }
                                if flags & 0x000002 != 0 {
                                    f += 4;
                                }
                                if flags & 0x000008 != 0 {
                                    default_dur = read_u32(tbody, f);
                                    f += 4;
                                }
                                if flags & 0x000010 != 0 {
                                    default_size = read_u32(tbody, f);
                                }
                            }
                            b"tfdt" => {
                                let version = tbody[0];
                                let base_decode = if version == 1 {
                                    read_u64(tbody, 4)
                                } else {
                                    read_u32(tbody, 4) as u64
                                };
                                if let Some(&exp) = expected_tfdt.get(&track_id)
                                    && exp != base_decode
                                {
                                    tfdt_discontinuities += 1;
                                }
                                cur_decode = Some(base_decode);
                            }
                            b"trun" => {
                                let version = tbody[0];
                                let flags = read_u32(tbody, 0) & 0x00ff_ffff;
                                let sample_count = read_u32(tbody, 4) as usize;
                                let mut f = 8usize;
                                if flags & 0x000001 != 0 {
                                    let _data_offset = read_i32(tbody, f);
                                    f += 4;
                                }
                                if flags & 0x000004 != 0 {
                                    f += 4;
                                }
                                trun_versions.entry(track_id).or_default().push(version);
                                let decode = cur_decode.as_mut().expect("tfdt before trun");
                                let samples = per_track_samples.entry(track_id).or_default();
                                for _ in 0..sample_count {
                                    let dur = if flags & 0x000100 != 0 {
                                        let v = read_u32(tbody, f);
                                        f += 4;
                                        v
                                    } else {
                                        default_dur
                                    };
                                    let size = if flags & 0x000200 != 0 {
                                        let v = read_u32(tbody, f);
                                        f += 4;
                                        v
                                    } else {
                                        default_size
                                    };
                                    if flags & 0x000400 != 0 {
                                        f += 4;
                                    }
                                    let cts: i64 = if flags & 0x000800 != 0 {
                                        let v = if version == 1 {
                                            read_i32(tbody, f) as i64
                                        } else {
                                            read_u32(tbody, f) as i64
                                        };
                                        f += 4;
                                        v
                                    } else {
                                        0
                                    };
                                    samples.push(WireSample {
                                        decode_tick: *decode,
                                        composition_tick: *decode as i64 + cts,
                                        duration_ticks: dur as u64,
                                        size,
                                    });
                                    *decode += dur as u64;
                                }
                                expected_tfdt.insert(track_id, *decode);
                            }
                            _ => {}
                        }
                        tpos += tsize;
                    }
                }
                mpos += msize;
            }
        }
        pos += box_len;
    }

    WireOracleResult {
        per_track_samples,
        trun_versions,
        tfdt_discontinuities,
        moof_count,
    }
}

fn mux_h264_aac_stream(
    element_name: &str,
    with_audio: bool,
    with_bframes: bool,
    fragment_duration: gst::ClockTime,
    chunk_duration: Option<gst::ClockTime>,
) -> Vec<u8> {
    let video_pad = if element_name == "cmafmux" {
        "sink"
    } else {
        "sink_0"
    };
    let mut h_video = gst_check::Harness::with_padnames(element_name, Some(video_pad), Some("src"));
    let mux = h_video.element().unwrap();
    mux.set_property("fragment-duration", fragment_duration);
    if let Some(cd) = chunk_duration {
        mux.set_property("chunk-duration", cd);
    }

    let video_caps = gst::Caps::builder("video/x-h264")
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("width", 320i32)
        .field("height", 240i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field(
            "codec_data",
            gst::Buffer::from_mut_slice(vec![
                0x01, 0x64, 0x00, 0x1e, 0xff, 0xe1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x1e, 0x01, 0x00,
                0x04, 0x68, 0xeb, 0xe3, 0xcb,
            ]),
        )
        .build();
    h_video.set_src_caps(video_caps);

    let mut h_audio = if with_audio {
        let mut h = gst_check::Harness::with_element(&mux, Some("sink_1"), None);
        let audio_caps = gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .field("rate", 48000i32)
            .field("channels", 2i32)
            .field("codec_data", gst::Buffer::from_mut_slice(vec![0x11, 0x90]))
            .build();
        h.set_src_caps(audio_caps);
        Some(h)
    } else {
        None
    };

    h_video.play();
    if let Some(ref mut h) = h_audio {
        h.play();
    }

    // 180 video frames at 30fps (6.0s), GOP length 63 (2.1s, misaligned with 2.0s fragments).
    // When with_bframes is true, use I-P-B-B-P-B-B display reordering.
    let total_video = 180u64;
    let total_audio = 281u64; // ~6.0s at 1024/48000s (21.333333...ms per frame)
    let mut v_idx = 0u64;
    let mut a_idx = 0u64;

    while v_idx < total_video || (with_audio && a_idx < total_audio) {
        let next_v_ns = v_idx * 1_000_000_000 / 30;
        let next_a_ns = a_idx * 1024 * 1_000_000_000 / 48000;
        if v_idx < total_video && (!with_audio || a_idx >= total_audio || next_v_ns <= next_a_ns) {
            let dts_ns = next_v_ns;
            let pts_idx = if with_bframes {
                let gop_pos = v_idx % 63;
                let gop_base = v_idx - gop_pos;
                if gop_pos == 0 {
                    v_idx
                } else if gop_pos % 3 == 1 && v_idx + 2 < total_video && gop_pos + 2 < 63 {
                    gop_base + gop_pos + 2
                } else if gop_pos % 3 == 2 || gop_pos % 3 == 0 {
                    v_idx - 1
                } else {
                    v_idx
                }
            } else {
                v_idx
            };
            let pts_ns = pts_idx * 1_000_000_000 / 30;
            let dur_ns = ((v_idx + 1) * 1_000_000_000 / 30) - next_v_ns;
            let mut buf =
                gst::Buffer::from_mut_slice(vec![(v_idx & 0xff) as u8; 16 + (v_idx as usize % 7)]);
            {
                let b = buf.get_mut().unwrap();
                b.set_pts(gst::ClockTime::from_nseconds(pts_ns));
                b.set_dts(gst::ClockTime::from_nseconds(dts_ns));
                b.set_duration(gst::ClockTime::from_nseconds(dur_ns));
                if v_idx % 63 != 0 {
                    b.set_flags(gst::BufferFlags::DELTA_UNIT);
                }
            }
            assert_eq!(h_video.push(buf), Ok(gst::FlowSuccess::Ok));
            v_idx += 1;
        } else if let Some(ref mut h) = h_audio {
            let pts_ns = next_a_ns;
            let dur_ns = ((a_idx + 1) * 1024 * 1_000_000_000 / 48000) - next_a_ns;
            let mut buf =
                gst::Buffer::from_mut_slice(vec![(a_idx & 0xff) as u8; 8 + (a_idx as usize % 5)]);
            {
                let b = buf.get_mut().unwrap();
                b.set_pts(gst::ClockTime::from_nseconds(pts_ns));
                b.set_duration(gst::ClockTime::from_nseconds(dur_ns));
            }
            assert_eq!(h.push(buf), Ok(gst::FlowSuccess::Ok));
            a_idx += 1;
        }
    }

    assert!(h_video.push_event(gst::event::Eos::new()));
    if let Some(ref mut h) = h_audio {
        assert!(h.push_event(gst::event::Eos::new()));
    }
    loop {
        let ev = h_video.pull_event().unwrap();
        if ev.type_() == gst::EventType::Eos {
            break;
        }
    }

    let mut out = Vec::new();
    while let Some(buf) = h_video.try_pull() {
        let map = buf.map_readable().unwrap();
        out.extend_from_slice(map.as_slice());
    }
    out
}

#[test]
fn test_wire_format_tfdt_continuity_and_cmaf_trun_v1() {
    init();

    // F1 + F8: 30fps H.264 with B-frames + 48kHz AAC across 200ms chunks must have
    // zero tfdt discontinuities on both tracks.
    let bytes = mux_h264_aac_stream("isofmp4mux", true, true, 2.seconds(), Some(200.mseconds()));
    let oracle = parse_isobmff_wire_oracle(&bytes);
    assert!(
        oracle.moof_count > 10,
        "Expected chunked moofs, got {}",
        oracle.moof_count
    );
    assert_eq!(
        oracle.tfdt_discontinuities, 0,
        "Expected zero tfdt discontinuities across chunked H.264+AAC"
    );
    assert_eq!(oracle.per_track_samples.get(&1).map(|v| v.len()), Some(180));
    assert_eq!(oracle.per_track_samples.get(&2).map(|v| v.len()), Some(281));

    // F7: CMAF (cmf2) video tracks must emit trun version 1 even without B-frames.
    let cmaf_bytes =
        mux_h264_aac_stream("cmafmux", false, false, 2.seconds(), Some(200.mseconds()));
    let cmaf_oracle = parse_isobmff_wire_oracle(&cmaf_bytes);
    assert_eq!(cmaf_oracle.tfdt_discontinuities, 0);
    let versions = cmaf_oracle
        .trun_versions
        .get(&1)
        .expect("video track truns");
    assert!(!versions.is_empty());
    assert!(
        versions.iter().all(|&v| v == 1),
        "CMAF video trun boxes must be version 1, got {:?}",
        versions
    );
}

#[test]
fn test_metamorphic_chunking_invariance_isobmff_timeline() {
    init();

    let baseline = parse_isobmff_wire_oracle(&mux_h264_aac_stream(
        "isofmp4mux",
        true,
        true,
        2.seconds(),
        None,
    ));
    assert_eq!(baseline.tfdt_discontinuities, 0);

    for chunk_ms in [100u64, 200, 500] {
        let chunked = parse_isobmff_wire_oracle(&mux_h264_aac_stream(
            "isofmp4mux",
            true,
            true,
            2.seconds(),
            Some(chunk_ms.mseconds()),
        ));
        assert_eq!(
            chunked.tfdt_discontinuities, 0,
            "chunk_duration={chunk_ms}ms had tfdt discontinuities"
        );
        assert_eq!(
            chunked.per_track_samples, baseline.per_track_samples,
            "chunk_duration={chunk_ms}ms diverged from non-chunked ISOBMFF timeline"
        );
    }
}

#[test]
fn test_chunked_caps_change_low_fps_open_gop_no_delta_fragment_start() {
    init();

    let fmp4mux_errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let errors_clone = std::sync::Arc::clone(&fmp4mux_errors);
    let _log_guard =
        gst::log::add_log_function(move |cat, level, _file, _func, _line, obj, msg| {
            if level == gst::DebugLevel::Error
                && cat.name() == "fmp4mux"
                && obj.is_some_and(|o| format!("{o:?}").contains("low_fps_caps_mux"))
                && let Some(text) = msg.get()
            {
                errors_clone.lock().unwrap().push(text.to_string());
            }
        });

    let mux = gst::ElementFactory::make("isofmp4mux")
        .name("low_fps_caps_mux")
        .build()
        .unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());
    mux.set_property_from_str("header-update-mode", "caps");

    let mut h_vid = gst_check::Harness::with_element(&mux, Some("sink_0"), Some("src"));
    let mut h_aud = gst_check::Harness::with_element(&mux, Some("sink_1"), None);

    let caps_low = h264_test_caps(6);
    let caps_high = gst::Caps::builder("video/x-h264")
        .field("width", 1440i32)
        .field("height", 1080i32)
        .field("framerate", gst::Fraction::new(15, 1))
        .field("stream-format", "avc")
        .field("alignment", "au")
        .field("codec_data", gst::Buffer::from_slice([5, 6, 7, 8]))
        .build();

    h_vid.set_src_caps(caps_low);
    h_aud.set_src_caps(aac_test_caps(1));
    h_vid.play();
    h_aud.play();

    let low_frames = 16u32;
    let high_frames = 10u32;
    let total_frames = low_frames + high_frames;
    let mut keyframe_ids = std::collections::HashSet::new();
    keyframe_ids.insert(0u32);
    keyframe_ids.insert(low_frames);

    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 0..low_frames {
                let pts = (i as u64 * 167).mseconds();
                assert_eq!(
                    h_vid.push(make_tagged_video_buf(
                        i,
                        pts,
                        Some(pts),
                        Some(167.mseconds()),
                        i == 0,
                    )),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_vid.set_src_caps(caps_high);
            let switch_base_ms = low_frames as u64 * 167;
            for j in 0..high_frames {
                let id = low_frames + j;
                let pts = (switch_base_ms + j as u64 * 67).mseconds();
                assert_eq!(
                    h_vid.push(make_tagged_video_buf(
                        id,
                        pts,
                        Some(pts),
                        Some(67.mseconds()),
                        j == 0,
                    )),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_vid.push_event(gst::event::Eos::new());
        });
        s.spawn(|| {
            for k in 0u64..160 {
                let apts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
                let anext = gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
                assert_eq!(
                    h_aud.push(make_tagged_audio_buf(k as u32, apts, anext - apts)),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_aud.push_event(gst::event::Eos::new());
        });
    });

    let out = collect_chunked_output(&mut h_vid);
    let errors = fmp4mux_errors.lock().unwrap();
    assert!(
        errors.is_empty(),
        "unexpected fmp4mux ERROR logs on low-fps caps switch: {errors:?}"
    );
    assert_eq!(out.video_ids, (0..total_frames).collect::<Vec<_>>());
    for (pts, seq, first_vid) in &out.fragments {
        if let Some(vid_id) = first_vid {
            assert!(
                keyframe_ids.contains(vid_id),
                "fragment seq={seq} at {pts} started on non-keyframe video id={vid_id}: {:?}",
                out.fragments
            );
        }
    }
}

#[test]
fn test_chunked_audio_caps_change_marks_delta_continuation_header() {
    init();

    let mut h_vid = gst_check::Harness::with_padnames("isofmp4mux", Some("sink_0"), Some("src"));
    let mux = h_vid.element().unwrap();
    mux.set_property("fragment-duration", 2.seconds());
    mux.set_property("chunk-duration", 100.mseconds());
    mux.set_property_from_str("header-update-mode", "caps");

    let mut h_aud = gst_check::Harness::with_element(&mux, Some("sink_1"), None);
    h_vid.set_src_caps(h264_test_caps(10));
    h_aud.set_src_caps(aac_test_caps(1));
    h_vid.play();
    h_aud.play();

    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 0u32..15 {
                let pts = (i as u64 * 100).mseconds();
                assert_eq!(
                    h_vid.push(make_tagged_video_buf(
                        i,
                        pts,
                        Some(pts),
                        Some(100.mseconds()),
                        i == 0 || i == 10,
                    )),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_vid.push_event(gst::event::Eos::new());
        });
        s.spawn(|| {
            for k in 0u64..70 {
                if k == 24 {
                    h_aud.set_src_caps(aac_test_caps(2));
                }
                let apts = gst::ClockTime::from_nseconds(k * 1024 * 1_000_000_000 / 48_000);
                let anext = gst::ClockTime::from_nseconds((k + 1) * 1024 * 1_000_000_000 / 48_000);
                assert_eq!(
                    h_aud.push(make_tagged_audio_buf(k as u32, apts, anext - apts)),
                    Ok(gst::FlowSuccess::Ok)
                );
            }
            h_aud.push_event(gst::event::Eos::new());
        });
    });

    let mut init_headers_seen = 0u32;
    let mut checked_post_switch_moof = false;
    while let Some(buf) = h_vid.try_pull() {
        let map = buf.map_readable().unwrap();
        let is_header = buf.flags().contains(gst::BufferFlags::HEADER);
        let is_discont = buf.flags().contains(gst::BufferFlags::DISCONT);
        if is_header && is_discont && map.len() >= 8 && &map[4..8] == b"ftyp" {
            init_headers_seen += 1;
            continue;
        }
        if init_headers_seen == 2 && is_header && !checked_post_switch_moof {
            assert!(
                buf.flags().contains(gst::BufferFlags::DELTA_UNIT),
                "fragment header continuing an open video GOP after audio caps change must be marked DELTA_UNIT"
            );
            checked_post_switch_moof = true;
        }
    }
    assert_eq!(init_headers_seen, 2);
    assert!(checked_post_switch_moof);
}
