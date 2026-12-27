use haki_dl::{DownloadOptions, MediaPart, MediaSegment, Playlist, Stream};
use std::time::Duration;

#[path = "../../src/live/timeout.rs"]
mod timeout;
use timeout::{live_timeouts, segment_timeout};

#[test]
fn each_track_uses_the_upper_median_of_its_last_sixteen_valid_durations() {
    let stream = |durations: &[f64]| Stream {
        playlist: Some(Playlist {
            is_live: true,
            media_parts: durations
                .chunks(5)
                .map(|part| MediaPart {
                    media_segments: part
                        .iter()
                        .map(|&duration| MediaSegment {
                            duration,
                            ..Default::default()
                        })
                        .collect(),
                })
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut samples = vec![40.; 32];
    samples.extend([8.; 8]);
    samples.extend([0., f64::NAN, -1., f64::INFINITY]);
    samples.extend([1.; 8]);
    let options = DownloadOptions::default();
    let sec = Duration::from_secs;
    assert_eq!(live_timeouts(&stream(&samples), &options), (sec(8), sec(8)));
    assert_eq!(live_timeouts(&stream(&[1.]), &options), (sec(3), sec(5)));
    assert_eq!(live_timeouts(&stream(&[30.]), &options), (sec(10), sec(15)));
    assert_eq!(live_timeouts(&stream(&[]), &options), (sec(5), sec(5)));
    let recent = Some(live_timeouts(&stream(&samples), &options));
    for window in [&[][..], &[0., f64::NAN, -1.]] {
        assert_eq!(
            timeout::estimate(&stream(window), &options, recent),
            (sec(8), sec(8))
        );
    }
    assert_eq!(
        timeout::estimate(&stream(&[2.]), &options, recent),
        (sec(3), sec(5))
    );
    let manual = DownloadOptions {
        http_request_timeout_explicit: true,
        ..options
    };
    assert_eq!(
        live_timeouts(&stream(&samples), &manual),
        (sec(100), sec(100))
    );
    assert_eq!(segment_timeout(0.25, sec(100)), Duration::from_millis(500));
    for duration in [0., -1., f64::NAN, f64::INFINITY, f64::MAX, 20.] {
        assert_eq!(segment_timeout(duration, sec(5)), sec(5));
    }
}
