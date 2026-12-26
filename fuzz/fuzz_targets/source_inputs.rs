#![no_main]

use std::sync::OnceLock;

use haki_dl::{ParserConfig, SourceLoader};
use libfuzzer_sys::fuzz_target;
use tokio::runtime::{Builder, Runtime};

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

    runtime().block_on(async {
        let _ = loader.load_segment_bytes(&base64_url, &config).await;
        let _ = loader.load_segment_bytes(&hex_url, &config).await;
    });
});

fn hex_text(data: &[u8]) -> String {
    let mut output = String::new();
    for byte in data.iter().take(512) {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("fuzz runtime should build")
    })
}
