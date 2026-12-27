#![cfg(feature = "rpc")]

use haki_dl::rpc::RpcSessionManager;
use serde_json::json;

#[test]
fn rejected_changes_leave_both_effective_options_and_snapshot_unchanged() {
    let manager = RpcSessionManager::new();
    assert!(
        manager
            .change_global_option(&json!({"httpVersion":"2","vod_select_parts":false}))
            .is_ok()
    );
    let saved = manager.get_global_option().ok();
    assert!(saved.is_some());
    for bad in [
        json!({"maxSpeed":"NaNM"}),
        json!({"threadCount":0}),
        json!({"downloadRetryCount":-1}),
        json!({"cookies":"local.txt"}),
        json!({"vodSelectParts":true}),
        json!({"live_idle_timeout":0}),
        json!({"custom_range":"0-1","liveCatchup":"00:00:02"}),
        json!({"custom_hls_scope":"invalid"}),
    ] {
        assert!(manager.change_global_option(&bad).is_err());
        assert_eq!(manager.get_global_option().ok(), saved);
    }
    assert!(
        manager
            .change_global_option(&json!({"live_catchup":"00:00:02"}))
            .is_ok()
    );
}

#[test]
fn shared_queue_views_keep_paused_jobs_without_a_runtime() -> haki_dl::rpc::RpcCallResult<()> {
    let owner = RpcSessionManager::new();
    assert!(
        owner
            .add_download("test.m3u8".into(), Default::default())
            .is_err()
    );
    let paused = owner.with_queue_config(haki_dl::rpc::RpcQueueConfig {
        enabled: true,
        pause_new_downloads: true,
        ..Default::default()
    });
    let id = paused.add_download("test.m3u8".into(), Default::default())?;
    assert!(paused.unpause(&id).is_err());
    assert_eq!(
        owner.tell_status(&id, &["status".into()])?,
        json!({"status":"paused"})
    );
    Ok(())
}
