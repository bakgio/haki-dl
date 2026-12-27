#![no_main]

use haki_dl::{
    SubtitleFormat, check_stpp_init, check_wvtt_init, extract_stpp_from_segments,
    extract_ttml_documents, extract_wvtt_from_segments, format_subtitle, parse_webvtt,
    parse_webvtt_bytes,
};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let text = String::from_utf8_lossy(data);
    let base_timestamp_ms = i64::from(data.first().copied().unwrap_or_default()) * 1000;
    for base in std::iter::once(base_timestamp_ms).chain((base_timestamp_ms != 0).then_some(0)) {
        let bytes = parse_webvtt_bytes(data, base);
        assert_eq!(parse_webvtt(&text, base).as_ref().ok(), bytes.as_ref().ok());
        if let Ok(mut subtitle) = bytes {
            let _ = format_subtitle(&subtitle, SubtitleFormat::Vtt);
            let _ = format_subtitle(&subtitle, SubtitleFormat::Srt);
            subtitle.left_shift_ms(base / 2);
        }
    }
    let _ = haki_dl::subtitle::repair_mux_timing(&text, base_timestamp_ms, 60_000);

    let style = match data.first().copied().unwrap_or_default() % 3 {
        0 => "italic",
        1 => "normal",
        _ => "oblique",
    };
    let sample = text
        .chars()
        .take(128)
        .filter(|c| !c.is_control() && !matches!(c, '<' | '&'))
        .collect::<String>();
    let inline = format!(
        r#"<tt><body><div><p begin="1s" end="3s">Start <span fontWeight="bold"><span fontStyle="{style}">{sample}</span><br/><span textDecoration="underline">end</span></span>.</p></div></body></tt>"#
    );
    for doc in [text.into_owned(), inline] {
        if let Ok(subtitle) = extract_ttml_documents(&[doc], base_timestamp_ms) {
            let _ = format_subtitle(&subtitle, SubtitleFormat::Vtt);
            let _ = format_subtitle(&subtitle, SubtitleFormat::Srt);
        }
    }

    let timescale = u32::from(data.get(1).copied().unwrap_or(1)).max(1);
    let segments = vec![data.to_vec()];
    let _ = check_wvtt_init(data);
    let _ = check_stpp_init(data);
    let _ = extract_wvtt_from_segments(&segments, timescale);
    let _ = extract_stpp_from_segments(&segments, i64::from(timescale), base_timestamp_ms);
});
