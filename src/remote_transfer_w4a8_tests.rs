use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn a_chunked_artifact_without_a_declared_length_is_checked_by_its_bytes() {
    use sha2::{Digest, Sha256};
    let body = b"PUBLIC-chunked-contents".to_vec();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = body.clone();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => head.extend_from_slice(&chunk[..read]),
            }
        }
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
            served.len()
        )
        .into_bytes();
        reply.extend_from_slice(&served);
        reply.extend_from_slice(b"\r\n0\r\n\r\n");
        let _ = stream.write_all(&reply).await;
        let _ = stream.shutdown().await;
    });
    let endpoint = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/bridge/")).unwrap();
    let digest: String = Sha256::digest(&body)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let descriptor_value = json!({
        "kind": "file",
        "runId": "PUBLIC-run",
        "artifactId": "PUBLIC-art",
        "filename": "PUBLIC-chunked.txt",
        "byteSize": body.len(),
        "sha256": digest,
        "mimeType": "text/plain"
    });
    let dir = tempfile::tempdir().unwrap();
    let transferred = transfer(
        &reqwest::Client::builder().no_proxy().build().unwrap(),
        &endpoint,
        None,
        &descriptor_value,
        &dir.path().join("PUBLIC-chunked.txt"),
        false,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(transferred.warning.is_none());
    assert_eq!(transferred.artifact["sizeBytes"], json!(body.len()));
    let path = PathBuf::from(transferred.artifact["path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), body);
}
