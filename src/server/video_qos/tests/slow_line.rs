//! A line that is much slower than the picture: down in one step, and quickly back
//! up once there is room again (neodesk#1301).
use super::*;

fn session() -> VideoQoS {
    let mut qos = VideoQoS::default();
    qos.on_connection_open(1);
    qos.new_display("display".to_owned());
    qos.set_support_changing_quality("display", true);
    seconds(&mut qos, 10, 20);
    qos
}

/// So many seconds with one reply each, of a moving picture on a 1280x800 screen
fn seconds(qos: &mut VideoQoS, delay: u32, count: usize) {
    for _ in 0..count {
        qos.advance_ms(1000);
        qos.user_network_delay(1, delay);
        qos.update_display_data("display", 30);
        report_bitrate(qos);
    }
}

fn report_bitrate(qos: &mut VideoQoS) {
    let ratio = qos.ratio();
    qos.store_bitrate((1100.0 * ratio) as u32);
}

#[test]
fn a_picture_more_than_a_second_late_goes_to_the_lowest_quality_at_once() {
    let mut qos = session();
    seconds(&mut qos, 3000, 2);
    assert!(qos.ratio() <= qos.min_ratio() * 1.02, "{}", qos.ratio());
}

/// The first late reply doesn't have to be followed by another two seconds of silence.
#[test]
fn the_next_probe_confirms_a_late_reply_after_a_second() {
    let mut qos = session();
    seconds(&mut qos, 2900, 1);
    assert_eq!(qos.ratio(), BR_BALANCED);
    qos.advance_ms(1000);
    qos.user_delay_response_elapsed(1, 1000);
    qos.update_display_data("display", 30);
    report_bitrate(&mut qos);
    assert!(qos.ratio() <= qos.min_ratio() * 1.02, "{}", qos.ratio());
}

/// About 220 kbit/s on every screen, and not below what the encoders can do.
#[test]
fn the_lowest_balanced_quality_is_a_bitrate() {
    // The bitrate at a ratio of 1: 1280x800, 1920x1080, 3840x2160, 1280x800 as H.264
    for (full, lowest) in [(1100, 0.2), (2073, 0.106), (5000, 0.1), (2200, 0.1)] {
        let mut qos = session();
        let ratio = qos.ratio();
        qos.store_bitrate((full as f32 * ratio) as u32);
        assert!((qos.min_ratio() - lowest).abs() < 0.001, "{full}");
    }
    for (quality, lowest) in [(Quality::Best, 0.6), (Quality::Custom(1.0), 0.1)] {
        let mut qos = session();
        qos.users.get_mut(&1).unwrap().quality = Some((1, quality));
        assert_eq!(qos.min_ratio(), lowest, "{quality:?} is somebody's choice");
    }
}

#[test]
fn one_late_reply_does_not_touch_the_quality() {
    let mut qos = session();
    seconds(&mut qos, 2200, 1);
    seconds(&mut qos, 10, 5);
    assert_eq!(qos.ratio(), BR_BALANCED);
}

#[test]
fn the_quality_is_back_within_seconds_once_the_line_is_good() {
    let mut qos = session();
    seconds(&mut qos, 3000, 6);
    let lowest = qos.ratio();
    seconds(&mut qos, 10, 5);
    assert!(
        qos.ratio() > BR_BALANCED * 0.6,
        "{lowest} -> {}",
        qos.ratio()
    );
    seconds(&mut qos, 10, 10);
    assert!(qos.ratio() > BR_BALANCED * 0.95, "{}", qos.ratio());
}

/// The line carries only half: after the first try the quality stays below what was
/// too much and goes on in small steps, instead of filling the queue again and again.
#[test]
fn the_way_back_slows_down_where_it_was_too_much() {
    let mut qos = session();
    seconds(&mut qos, 3000, 6);
    while qos.ratio() < 0.4 {
        seconds(&mut qos, 10, 1);
    }
    let too_much = qos.ratio();
    seconds(&mut qos, 400, 3);
    assert!(qos.ratio() < too_much);
    let mut before = qos.ratio();
    for _ in 0..12 {
        seconds(&mut qos, 10, 1);
        let now = qos.ratio();
        if now > too_much * 0.9 {
            assert!(
                now <= before * 1.151,
                "{before} -> {now}, too much was {too_much}"
            );
        }
        before = now;
    }
}
