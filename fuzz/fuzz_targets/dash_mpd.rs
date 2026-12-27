#![no_main]

#[path = "support/number.rs"]
mod numbers;
use numbers::number;

use haki_dl::{DashParser, ParserConfig};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let raw = String::from_utf8_lossy(data);
    let parser = DashParser::new();
    let config = ParserConfig::default();
    if let Ok(mut parsed) = parser.parse(&raw, "https://example.invalid/fuzz/stream.mpd", &config) {
        let _ = haki_dl::auto_select_for_extractor(
            &parsed.streams,
            Some(haki_dl::ExtractorType::MpegDash),
        );
        let _ = haki_dl::interactive_default_streams(&parsed.streams);
        if parsed.is_dynamic {
            haki_dl::sync_live_startup_windows(
                &mut parsed.streams,
                i32::from(data.first().copied().unwrap_or_default()),
            );
        } else {
            for p in parsed
                .streams
                .iter_mut()
                .filter_map(|s| s.playlist.as_mut())
            {
                p.capture_vod_timeline();
            }
            let _ = haki_dl::vod::list_parts(&parsed.streams);
            let _ = haki_dl::vod::drop_parts(&mut parsed.streams, &[0]);
        }
        let _ = haki_dl::selection::clean_ad_segments(&mut parsed.streams, &["advert".into()]);
    }
    let synthetic = synthetic_mpd(data);
    let url = "https://example.invalid/fuzz/stream.mpd";
    if let Ok(mut parsed) = parser.parse(&synthetic, url, &config) {
        if parsed.is_dynamic {
            let refresh = synthetic.replace("<!--label-->", "<Label>Boost</Label>");
            let _ = parser.refresh_streams(&mut parsed.streams, &refresh, url, &config);
        } else {
            let _ = haki_dl::interactive_default_streams(&parsed.streams);
            let _ = haki_dl::vod::list_parts(&parsed.streams);
            let index = i64::from(data.get(3).copied().unwrap_or_default() % 8);
            let range = haki_dl::CustomRange::Segment {
                input: format!("{index}-{}", index + 1),
                start_index: index,
                end_index: index + 1,
            };
            haki_dl::apply_custom_range(&mut parsed.streams, Some(&range));
            let _ = haki_dl::vod::list_parts(&parsed.streams);
        }
    }
});

fn synthetic_mpd(data: &[u8]) -> String {
    let id = ascii_token(data, 0, 24);
    let bandwidth = number(data, 1, 1, 9_999_999);
    let width = number(data, 2, 1, 7680);
    let height = number(data, 3, 1, 4320);
    let timescale = number(data, 4, 1, 100_000);
    let duration = number(data, 5, 1, 10_000);
    // Expanding a negative repeat must remain cheap even at large timescales.
    let span = 8.0 * f64::from(duration) / f64::from(timescale);
    let rate = match data.get(7).copied().unwrap_or_default() % 3 {
        0 => "30000/1001",
        1 => "25",
        _ => "23.976",
    };
    let repeat = i32::from(data.get(6).copied().unwrap_or_default() % 6) - 2;
    if data.first().is_some_and(|byte| byte & 7 == 7) {
        return format!(
            r#"<MPD type="dynamic"><Period><AdaptationSet mimeType="audio/mp4">
            <Representation id="main"><SegmentList duration="2"><Initialization sourceURL="init.mp4"/><SegmentURL media="a.m4s"/></SegmentList></Representation>
            <Representation id="{id}"><!--label--><SegmentList duration="2"><Initialization sourceURL="init.mp4"/><SegmentURL media="b.m4s"/></SegmentList></Representation>
            </AdaptationSet></Period></MPD>"#
        );
    }
    if data.first().is_some_and(|byte| byte & 7 == 4) {
        return format!(
            r#"<MPD><Period><AdaptationSet mimeType="video/mp4"><Representation id="{id}">
            <SegmentList timescale="{timescale}" presentationTimeOffset="{width}">
            <SegmentTimeline><S t="{width}" d="{duration}" r="{repeat}"/></SegmentTimeline>
            <SegmentURL media="file.mp4" mediaRange="0-9"/><SegmentURL media="file.mp4" mediaRange="10-29"/>
            </SegmentList></Representation></AdaptationSet></Period></MPD>"#
        );
    }
    if data.first().is_some_and(|byte| byte & 3 == 2) {
        let next = match data.get(2).copied().unwrap_or_default() % 4 {
            0 => "",
            1 => r#"videoRange="PQ""#,
            2 => r#"codecs="hvc1""#,
            _ => r#"codecs="avc1.640028""#,
        };
        return format!(
            r#"<MPD><Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><Label>First</Label>
            <Representation id="{id}" videoRange="SDR" codecs="avc1.640028" width="{width}" height="{height}" frameRate="{rate}"><BaseURL>a.mp4</BaseURL></Representation>
            <Representation id="low" width="160" height="90"><BaseURL>c.mp4</BaseURL></Representation></AdaptationSet></Period>
            <Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><Label>Second</Label>
            <Representation id="low" width="160" height="90"><BaseURL>d.mp4</BaseURL></Representation>
            <Representation id="{id}" width="{width}" height="{height}" {next}><BaseURL>b.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"#
        );
    }
    if data.first().is_some_and(|byte| byte & 1 != 0) {
        let label = match data.get(1).copied().unwrap_or_default() % 3 {
            0 => "",
            1 => "<Label> </Label><Label>ENGLISH</Label>",
            _ => "<Label>Other</Label>",
        };
        return format!(
            r#"<MPD type="static">
        <Period duration="PT2S"><AdaptationSet mimeType="audio/mp4" lang="en-US"><Label>English</Label>
        <AudioChannelConfiguration value="2"/>
        <Representation id="a" bandwidth="{bandwidth}"><AudioChannelConfiguration value="{width}"/><BaseURL>a.m4a</BaseURL></Representation></AdaptationSet></Period>
        <Period duration="PT2S"><SegmentBase timescale="{timescale}"/><AdaptationSet mimeType="audio/mp4" lang="en-us">{label}
        <Representation id="{id}" bandwidth="{bandwidth}"><BaseURL>b.m4a</BaseURL><SegmentBase presentationTimeOffset="{duration}"/></Representation>
        </AdaptationSet></Period></MPD>"#
        );
    }
    format!(
        r#"<MPD type="static" mediaPresentationDuration="PT{span}S">
  <BaseURL>https://cdn.example.invalid/{id}/</BaseURL>
  <Period id="p0">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.640028" frameRate="{rate}">
      <Representation id="{id}" bandwidth="{bandwidth}" width="{width}" height="{height}">
        <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc" cenc:default_KID="00112233-4455-6677-8899-aabbccddeeff" xmlns:cenc="urn:mpeg:cenc:2013"/>
        <SegmentTemplate timescale="{timescale}" initialization="init-$RepresentationID$.mp4" media="seg-$Time$.m4s">
          <SegmentTimeline><S t="0" d="{duration}" r="{repeat}"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
    )
}

fn ascii_token(data: &[u8], start: usize, max_len: usize) -> String {
    let mut token = String::new();
    for byte in data.iter().skip(start).take(max_len) {
        let ch = match byte {
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => char::from(*byte),
            _ => '_',
        };
        token.push(ch);
    }
    if token.is_empty() {
        "fuzz".to_string()
    } else {
        token
    }
}
