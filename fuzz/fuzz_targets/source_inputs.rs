#![no_main]

#[path = "../../src/source/encoding.rs"]
mod encoding;

#[path = "support/runtime.rs"]
mod runtime;

use haki_dl::{ParserConfig, SourceLoader};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 8192;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let text = String::from_utf8_lossy(data);
    // Exercise malformed encodings and verify full scalar round trips.
    let _ = encoding::decode(data, None);
    for mark in [
        &[0xff, 0xfe, 0, 0][..],
        &[0, 0, 0xfe, 0xff],
        &[0xfe, 0xff],
        &[0xff, 0xfe],
    ] {
        assert!((1..=mark.len()).all(|n| encoding::possible_mark(&mark[..n])));
        let _ = encoding::decode(&[mark, data].concat(), None);
    }
    for encode in [u32::to_be_bytes, u32::to_le_bytes] {
        let bytes = std::iter::once('\u{feff}')
            .chain(text.chars())
            .flat_map(|c| encode(u32::from(c)))
            .collect::<Vec<_>>();
        assert_eq!(
            encoding::decode(&bytes, Some("utf-16")).as_deref(),
            Some(text.as_ref())
        );
    }
    let base64_url = format!("base64://{text}");
    let hex_url = format!("hex://{}", hex_text(data));
    let loader = SourceLoader::new();
    let config = ParserConfig::default();

    runtime::get().block_on(async {
        let _ = loader.load_segment_bytes(&base64_url, &config).await;
        let decoded = loader.load_segment_bytes(&hex_url, &config).await;
        assert_eq!(decoded.as_deref().ok(), Some(&data[..data.len().min(512)]));
    });
});

fn hex_text(data: &[u8]) -> String {
    let mut output = String::new();
    for byte in data.iter().take(512) {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}
