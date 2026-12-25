//! The frame rate modes 30 and 60 of the caller's menu hold their rate, and what
//! happens when an encoder can't lower its bitrate any more.
use super::*;

/// A session in a frame rate mode: 30, 60 or adaptive (up to 60)
fn session(mode: &str, support_changing_quality: bool) -> VideoQoS {
    let mut qos = VideoQoS::default();
    qos.on_connection_open(1);
    qos.new_display("display".to_owned());
    qos.set_support_changing_quality("display", support_changing_quality);
    qos.store_bitrate(700);
    qos.user_custom_fps(1, if mode == "30" { 30 } else { 60 });
    qos.user_auto_adjust_fps(1, if mode == "adaptive" { 60 } else { 0 });
    seconds(&mut qos, 10, 20);
    qos
}

/// So many seconds with one reply each
fn seconds(qos: &mut VideoQoS, delay: u32, count: usize) {
    for _ in 0..count {
        qos.advance_ms(1000);
        qos.user_network_delay(1, delay);
        qos.update_display_data("display", 30);
    }
}

#[test]
fn modes_30_and_60_hold_their_rate_on_a_bad_line() {
    for (mode, fps) in [("30", 30), ("60", 60)] {
        let mut qos = session(mode, true);
        assert_eq!(qos.fps(), fps);
        let ratio = qos.ratio();
        for _ in 0..30 {
            seconds(&mut qos, 900, 1);
            assert_eq!(qos.fps(), fps, "mode {mode}");
        }
        assert!(qos.ratio() < ratio / 2.0, "the quality gives way instead");
    }
}

/// Nothing is sent then (video_service.rs), a new picture would only wait behind the others.
#[test]
fn the_picture_is_far_behind_until_the_answers_are_on_time_again() {
    for mode in ["30", "60", "adaptive"] {
        let mut qos = session(mode, true);
        qos.user_delay_response_elapsed(1, 2100);
        qos.user_network_delay(1, 2200);
        assert!(!qos.far_behind(), "one short stall");

        qos.user_delay_response_elapsed(1, 2100);
        assert!(qos.far_behind(), "the second one in a row");
        qos.user_network_delay(1, 3500);
        assert!(qos.far_behind(), "an answer from the end of a long queue");
        qos.user_network_delay(1, 600);
        assert!(!qos.far_behind(), "the queue is short again");

        qos.user_network_delay(1, 10);
        qos.user_delay_response_elapsed(1, 3000);
        assert!(qos.far_behind(), "three seconds are no short stall");
    }
}

#[test]
fn adaptive_lowers_the_rate_on_a_bad_line() {
    let mut qos = session("adaptive", true);
    assert_eq!(qos.fps(), 60);
    seconds(&mut qos, 900, 30);
    assert!(qos.fps() < 30, "{}", qos.fps());
}

/// MediaCodec stops at the lowest bitrate the phone names.
#[test]
fn the_rate_gives_way_when_the_encoder_goes_no_lower() {
    let mut qos = session("30", true);
    seconds(&mut qos, 900, 5);
    let ratio = qos.ratio();
    qos.set_lowest_bitrate("display", true);
    seconds(&mut qos, 900, 20);
    assert!(qos.fps() < 15, "{}", qos.fps());
    assert_eq!(qos.ratio(), ratio, "nothing to win, and a longer way back");

    // The line is good again: the quality rises, the encoder follows, the rate is held
    seconds(&mut qos, 10, 5);
    assert!(qos.ratio() > ratio);
    qos.set_lowest_bitrate("display", false);
    seconds(&mut qos, 10, 1);
    assert_eq!(qos.fps(), 30);
}

/// VAAPI can't change its bitrate while it runs.
#[test]
fn the_rate_gives_way_when_the_encoder_has_only_one_bitrate() {
    let mut qos = session("30", false);
    assert_eq!(qos.fps(), 30);
    seconds(&mut qos, 900, 20);
    assert!(qos.fps() < 15, "{}", qos.fps());
    seconds(&mut qos, 10, 10);
    assert_eq!(qos.fps(), 30);
}
