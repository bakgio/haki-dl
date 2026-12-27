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
        if let Ok(mut master) = HlsParser::new()
            .parse(&text, "https://example.invalid/fuzz/master.m3u8", &config)
            .await
        {
            if !master.is_master {
                for playlist in master
                    .streams
                    .iter_mut()
                    .filter_map(|s| s.playlist.as_mut())
                {
                    playlist.capture_vod_timeline();
                }
                if let Some(mut captions) = master.streams.first().cloned() {
                    captions.media_type = Some(haki_dl::MediaType::Subtitles);
                    let _ = haki_dl::selection::clean_ad_segments(
                        &mut master.streams,
                        &["advert".into()],
                    );
                    master.streams.push(captions);
                }
                haki_dl::vod::align_hls_subtitles(&mut master.streams);
                let _ = haki_dl::vod::list_parts(&master.streams);
                return;
            }
            let _ = haki_dl::interactive_default_streams(&master.streams);
            let _ = haki_dl::auto_select_for_extractor(
                &master.streams,
                Some(haki_dl::ExtractorType::Hls),
            );
            for pattern in ["^(ec-3|mp4a)", "(?i)(avc1|hvc1|av01)"] {
                let filter = haki_dl::StreamFilter {
                    bandwidth_min: Some(i64::from(data.last().copied().unwrap_or_default()) * 1000),
                    codecs: Some(pattern.into()),
                    ..haki_dl::StreamFilter::all()
                };
                let _ = haki_dl::filter_keep(&master.streams, Some(&filter));
            }
        }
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
