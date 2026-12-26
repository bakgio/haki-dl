#![no_main]

use haki_dl::{
    CustomKey, EncryptionMethod, MediaType, Stream, SubtitleFormat, decrypt_hls_segment_bytes,
    format_save_pattern, format_subtitle, read_mp4_protection_info, redact_secrets,
    save_name_from_input_with_suffix, valid_file_name,
};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let text = String::from_utf8_lossy(data);
    let _ = valid_file_name(&text, "_", true);
    let _ = save_name_from_input_with_suffix(&text, "fuzz".to_string(), true);
    let _ = redact_secrets(&text);
    let _ = read_mp4_protection_info(data);

    let stream = Stream {
        media_type: Some(media_type(data.first().copied().unwrap_or_default())),
        codecs: Some(text.chars().take(24).collect()),
        language: Some("en".to_string()),
        resolution: Some("1920x1080".to_string()),
        bandwidth: Some(i64::from(data.get(1).copied().unwrap_or_default())),
        frame_rate: Some(f64::from(data.get(2).copied().unwrap_or_default())),
        channels: Some("2CH".to_string()),
        video_range: Some("SDR".to_string()),
        ..Stream::default()
    };
    let _ = format_save_pattern(&text, &stream, Some("fuzz"), usize::from(data.len() % 16));

    let method = match data.get(3).copied().unwrap_or_default() % 5 {
        0 => EncryptionMethod::Aes128,
        1 => EncryptionMethod::Aes128Ecb,
        2 => EncryptionMethod::Chacha20,
        3 => EncryptionMethod::SampleAesCtr,
        _ => EncryptionMethod::None,
    };
    let key = fixed_bytes(data, 4, 32);
    let iv = fixed_bytes(data, 36, 16);
    let _ = decrypt_hls_segment_bytes(method, data, Some(&key), Some(&iv));

    let custom_keys = vec![
        CustomKey::Key {
            key_hex: "000102030405060708090a0b0c0d0e0f".to_string(),
        },
        CustomKey::Kid {
            kid_hex: "00112233445566778899aabbccddeeff".to_string(),
            key_hex: "000102030405060708090a0b0c0d0e0f".to_string(),
        },
    ];
    let _ = haki_dl::custom_keys_to_pairs(&custom_keys);

    if let Ok(subtitle) = haki_dl::parse_webvtt_bytes(data, 0) {
        let _ = format_subtitle(&subtitle, SubtitleFormat::Srt);
        let _ = format_subtitle(&subtitle, SubtitleFormat::Vtt);
    }
});

fn media_type(value: u8) -> MediaType {
    match value % 4 {
        0 => MediaType::Video,
        1 => MediaType::Audio,
        2 => MediaType::Subtitles,
        _ => MediaType::ClosedCaptions,
    }
}

fn fixed_bytes(data: &[u8], offset: usize, len: usize) -> Vec<u8> {
    let mut output = vec![0; len];
    for (index, value) in output.iter_mut().enumerate() {
        *value = data.get(offset + index).copied().unwrap_or_default();
    }
    output
}
