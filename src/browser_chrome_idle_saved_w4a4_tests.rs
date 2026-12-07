use super::*;
use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

async fn connection(profile: Option<Arc<ProfileRegistry>>) -> ChromeConnection {
    let (client, _server) = tokio::io::duplex(4096);
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    ChromeConnection {
        endpoint: AttachmentEndpoint {
            host: "127.0.0.1".into(),
            port: 1,
            browser_ws_endpoint: "ws://127.0.0.1:1/devtools/browser/PUBLIC-idle".into(),
        },
        browser: Cdp::from_socket(socket, Duration::from_secs(1)),
        profile,
        child: None,
        identity: None,
        keep_browser: false,
        bootstrap_lock: None,
        bootstrap_admission: None,
        temporary_profile: None,
        copied_group: None,
        #[cfg(windows)]
        copied_job: None,
        fresh: None,
        idle_startup: None,
        attachment: None,
    }
}

#[tokio::test]
async fn an_invalid_idle_owner_hint_keeps_the_recorded_one() {
    let home = tempfile::tempdir().unwrap();
    let registry = ProfileRegistry::open(home.path()).unwrap();
    let connection = connection(Some(registry)).await;
    connection.record_idle_owner("PUBLIC-idle-owner");
    assert_eq!(
        connection.idle_owner_hint().as_deref(),
        Some("PUBLIC-idle-owner")
    );
    // The hint is best effort: a refused write is reported, not raised.
    connection.record_idle_owner("../escape");
    assert_eq!(
        connection.idle_owner_hint().as_deref(),
        Some("PUBLIC-idle-owner")
    );
}

#[tokio::test]
async fn a_launch_without_idle_startup_has_no_close_authority() {
    let connection = connection(None).await;
    assert!(connection.idle_owner_hint().is_none());
    assert!(
        connection
            .idle_disposal_owner("PUBLIC-session", &ProcessIdentity::current().unwrap())
            .unwrap()
            .is_none()
    );
}
