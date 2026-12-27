#![no_main]

#[path = "support/number.rs"]
mod numbers;
use numbers::number;

use haki_dl::{MssParser, ParserConfig};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 64 * 1024;
const AVC_PRIVATE_DATA: &str =
    "000000016742001ee90140f016e808080a000003000200000300641e2c5c900000000168ce3c80";

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let raw = String::from_utf8_lossy(data);
    let parser = MssParser::new();
    let config = ParserConfig::default();
    let _ = parser.parse(
        &raw,
        "https://example.invalid/fuzz/stream.ism/Manifest",
        &config,
    );
    let synthetic = synthetic_mss(data);
    let _ = parser.parse(
        &synthetic,
        "https://example.invalid/fuzz/stream.ism/Manifest",
        &config,
    );
});

fn synthetic_mss(data: &[u8]) -> String {
    let bitrate = number(data, 0, 1, 9_999_999);
    let duration = number(data, 1, 1, 600_000_000);
    // Bound the number of generated fragments for open repeats.
    let chunk = number(data, 2, duration.div_ceil(128), duration);
    let repeat = i32::from(data.get(3).copied().unwrap_or_default() % 6) - 2;
    let live = if data.get(4).copied().unwrap_or_default() & 1 == 0 {
        "false"
    } else {
        "true"
    };
    let start = number(data, 5, 0, duration - 1);
    let scale = number(data, 7, 1, 10_000_000);
    let following = if data.get(6).is_some_and(|b| b & 1 == 1) {
        format!(r#"<c t="{duration}" d="{chunk}"/>"#)
    } else {
        String::new()
    };
    format!(
        r#"<SmoothStreamingMedia TimeScale="10000000" Duration="{duration}" IsLive="{live}">
  <StreamIndex Type="video" TimeScale="{scale}" Name="video" Url="QualityLevels({{bitrate}})/Fragments(video={{start time}})">
    <QualityLevel Index="v1" Bitrate="{bitrate}" FourCC="H264" MaxWidth="1280" MaxHeight="720" CodecPrivateData="{AVC_PRIVATE_DATA}"/>
    <c t="{start}" d="{chunk}" r="{repeat}"/>{following}
  </StreamIndex>
  <StreamIndex Type="audio" Name="audio" Language="en" Url="QualityLevels({{Bitrate}})/Fragments(audio={{start_time}})">
    <QualityLevel Index="a1" Bitrate="128000" FourCC="AACL" SamplingRate="48000" Channels="2"/>
    <c t="0" d="{chunk}"/>
  </StreamIndex>
  <StreamIndex Type="text" Name="text" Language="en" Url="text/{{start_time}}">
    <QualityLevel Index="s1" Bitrate="0" FourCC="TTML"/>
    <c t="0" d="{chunk}"/>
  </StreamIndex>
</SmoothStreamingMedia>"#
    )
}
