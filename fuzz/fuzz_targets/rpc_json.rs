#![no_main]

use haki_dl::rpc::{RpcQueueConfig, RpcSessionManager};
use libfuzzer_sys::fuzz_target;
use serde_json::{Value, json};

const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }

    let manager = RpcSessionManager::new().with_queue_config(RpcQueueConfig {
        enabled: true,
        max_concurrent_downloads: 2,
        pause_new_downloads: true,
    });
    let parsed = serde_json::from_slice::<Value>(data).unwrap_or(Value::Null);
    let synthetic = synthetic_options(data);

    let _ = manager.change_global_option(&parsed);
    let _ = manager.change_global_option(&synthetic);
    exercise_manager(&manager, parsed, data);
    exercise_manager(&manager, synthetic, data);
    let _ = manager.global_stat();
    let _ = manager.get_global_option();
    let _ = manager.tell_active(&[]);
    let _ = manager.tell_waiting(0, 32, &[]);
    let _ = manager.tell_stopped(0, 32, &[]);
    let _ = manager.pause_all();
    let _ = manager.purge_download_results();
});

fn exercise_manager(manager: &RpcSessionManager, options: Value, data: &[u8]) {
    let input = format!(
        "https://example.invalid/fuzz/{}.m3u8",
        data.first().copied().unwrap_or_default()
    );
    let position = data.get(1).copied().map(|value| i64::from(value % 4));
    if let Ok(gid) = manager.add_download_from_value(input.clone(), Some(options.clone()), position)
    {
        let keys = vec![
            "gid".to_string(),
            "status".to_string(),
            "totalLength".to_string(),
            "completedLength".to_string(),
        ];
        let _ = manager.tell_status(&gid, &keys);
        let _ = manager.get_uris(&gid);
        let _ = manager.get_files(&gid);
        let _ = manager.get_servers(&gid);
        let _ = manager.get_option(&gid);
        let _ = manager.change_position(
            &gid,
            i64::from(data.get(2).copied().unwrap_or(0)),
            "POS_SET",
        );
        let _ = manager.change_option(&gid, &options);
        let replacement = "https://example.invalid/fuzz/replacement.m3u8".to_string();
        let _ = manager.change_uri(&gid, 1, &[input], &[replacement], Some(0));
        let _ = manager.pause(&gid);
        let _ = manager.remove(&gid);
        let _ = manager.remove_download_result(&gid);
    }
}

fn synthetic_options(data: &[u8]) -> Value {
    let thread_count = i64::from(data.get(2).copied().unwrap_or(1) % 32);
    let retry_count = i64::from(data.get(3).copied().unwrap_or(1) % 8);
    let timeout = i64::from(data.get(4).copied().unwrap_or(1) % 120);
    let selector = data.get(5).copied().unwrap_or_default();
    json!({
        "saveName": format!("fuzz_{}", selector),
        "threadCount": thread_count,
        "downloadRetryCount": retry_count,
        "httpRequestTimeout": timeout,
        "autoSelect": selector & 1 == 0,
        "binaryMerge": selector & 2 == 0,
        "customRange": "0-1",
        "keys": ["00112233445566778899aabbccddeeff:000102030405060708090a0b0c0d0e0f"],
        "selectVideo": ["best"],
        "selectAudio": ["best"],
        "selectSubtitle": ["all"],
        "subFormat": if selector & 4 == 0 { "SRT" } else { "VTT" },
        "muxAfterDone": if selector & 8 == 0 { "mp4:muxer=ffmpeg" } else { "mkv:muxer=mkvmerge" },
    })
}
