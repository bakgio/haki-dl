#![no_main]

#[path = "support/runtime.rs"]
mod runtime;

use haki_dl::parse_args;
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 4096;
const VALUE_OPTIONS: &[&str] = &[
    "--save-name",
    "--save-dir",
    "--tmp-dir",
    "--base-url",
    "--thread-count",
    "--download-retry-count",
    "--http-request-timeout",
    "--max-speed",
    "--custom-proxy",
    "--header",
    "--key",
    "--decryption-engine",
    "--custom-hls-method",
    "--custom-hls-key",
    "--custom-hls-iv",
    "--custom-range",
    "--select-video",
    "--select-audio",
    "--select-subtitle",
    "--drop-video",
    "--drop-audio",
    "--drop-subtitle",
    "--sub-format",
    "--mux-after-done",
    "--live-record-limit",
    "--live-wait-time",
    "--live-idle-timeout",
    "--live-catchup",
    "--vod-drop-parts",
    "--live-take-count",
    "--task-start-at",
    "--log-level",
    "--ui-language",
    "--morehelp",
    "--rpc-listen",
    "--rpc-listen-port",
    "--rpc-secret",
    "--rpc-user",
    "--rpc-passwd",
    "--rpc-max-request-size",
    "--rpc-max-concurrent-downloads",
];
const FLAGS: &[&str] = &[
    "--auto-select",
    "--skip-merge",
    "--skip-download",
    "--binary-merge",
    "--no-log",
    "--no-date-info",
    "--write-meta-json",
    "--sub-only",
    "--append-url-params",
    "--live-real-time-merge",
    "--live-pipe-mux",
    "--live-perform-as-vod",
    "--vod-select-parts",
    "--vod-list-parts",
    "--enable-rpc",
    "--rpc-listen-all",
    "--rpc-secure",
    "--rpc-allow-origin-all",
    "--rpc-queue",
    "--pause",
    "--version",
    "--help",
];

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let args = build_args(data);
    runtime::get().block_on(async {
        let _ = parse_args(args).await;
    });
});

fn build_args(data: &[u8]) -> Vec<String> {
    let mut args = Vec::new();
    if data.last().copied().unwrap_or_default() & 0x80 == 0 {
        args.push("https://example.invalid/fuzz/master.m3u8".to_string());
    }
    for chunk in data.chunks(5).take(48) {
        let selector = chunk.first().copied().unwrap_or_default();
        // The low bit chooses the table. Reusing it for the slot would
        // make half of any even-sized table unreachable.
        let slot = usize::from(selector >> 1);
        if selector & 1 == 0 {
            let option = VALUE_OPTIONS[slot % VALUE_OPTIONS.len()];
            args.push(option.to_string());
            args.push(value_token(chunk));
        } else {
            let option = FLAGS[slot % FLAGS.len()];
            args.push(option.to_string());
        }
    }
    args
}

fn value_token(bytes: &[u8]) -> String {
    if let Some(tag @ 240..=255) = bytes.get(1) {
        let edges = [
            "1e20",
            "NaN",
            "-1",
            "0",
            "inf",
            "0.1K",
            "1e-40",
            "18446744073709551616",
        ];
        return edges[usize::from(*tag) % edges.len()].to_owned();
    }
    let mut value = String::new();
    for byte in bytes.iter().skip(1).take(4) {
        let ch = match byte {
            b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
            | b'.'
            | b':'
            | b'/'
            | b'_'
            | b'-'
            | b'='
            | b',' => char::from(*byte),
            _ => '_',
        };
        value.push(ch);
    }
    if value.is_empty() {
        "0".to_string()
    } else {
        value
    }
}
