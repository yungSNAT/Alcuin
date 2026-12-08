use super::*;
use serde_json::json;

#[test]
fn a_staged_upload_that_is_not_text_is_listed_as_skipped() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let meta = store
        .create(json!({"prompt":"PUBLIC browser prompt"}), home.path(), None)
        .unwrap();
    let id = meta["id"].as_str().unwrap();
    let binary = home.path().join("public.bin");
    let bytes = b"PUBLIC\0binary";
    fs::write(&binary, bytes).unwrap();
    let staged = crate::browser_inputs::StagedUploads::capture(
        &store,
        id,
        &[crate::browser_prompt::Attachment {
            path: binary,
            display_path: "public.bin".into(),
            size_bytes: bytes.len() as u64,
            generated_bundle: false,
            scanned_sha256: None,
        }],
    )
    .unwrap();
    let prompt = "PUBLIC browser prompt";
    let request = json!({
        "version": 1,
        "sessionId": id,
        "reservationId": "PUBLIC-reservation",
        "prompt": prompt,
        "promptSha256": crate::artifacts::sha256(prompt.as_bytes()),
        "optionsSha256": crate::artifacts::sha256(&serde_json::to_vec(&meta["options"]).unwrap()),
        "uploadPaths": staged.paths().unwrap(),
        "stagedUploads": staged,
    });
    fs::write(
        store.directory(id).unwrap().join("browser-request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();

    let (files, skipped) = saved_files(&store, id, &meta).unwrap().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].text, prompt);
    assert_eq!(skipped, ["public.bin"]);
}
