#![no_main]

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
