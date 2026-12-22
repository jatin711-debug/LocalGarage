use lg_daemon::nat::{get_local_ip, setup_auto_remote};

#[tokio::test]
async fn nat_local_ip_and_auto_remote_setup() {
    let local_ip = get_local_ip();
    assert!(local_ip.is_some());

    let node_id = "018f3a5b9c1d2e3f";
    let remote_info = setup_auto_remote(
        7700,
        node_id,
        Some("AABBCCDDEEFF00112233445566778899".to_string()),
    )
    .await;

    assert_eq!(remote_info.local_port, 7700);
    assert!(remote_info.magic_uri.starts_with("lg://018f3a5b9c1d2e3f@"));
    assert!(remote_info
        .magic_uri
        .contains("fp=AABBCCDDEEFF00112233445566778899"));
}
