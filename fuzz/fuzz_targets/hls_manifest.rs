#![no_main]

use std::sync::OnceLock;

use haki_dl::{HlsParser, ParserConfig};
use libfuzzer_sys::fuzz_target;
use tokio::runtime::{Builder, Runtime};

const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let body = String::from_utf8_lossy(data);
    let text = if body.starts_with("#EXTM3U") {
        body.into_owned()
    } else {
        format!("#EXTM3U\n{body}")
    };
    let config = ParserConfig {
        url: "https://example.invalid/fuzz/master.m3u8".to_string(),
        original_url: "https://example.invalid/fuzz/master.m3u8".to_string(),
        key_retry_count: 0,
        custom_key: Some(vec![0; 16]),
        custom_iv: Some(vec![0; 16]),
        ..ParserConfig::default()
    };

    runtime().block_on(async {
        let _ = HlsParser::new()
            .parse(&text, "https://example.invalid/fuzz/master.m3u8", &config)
            .await;
    });
});

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("fuzz runtime should build")
    })
}
