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
