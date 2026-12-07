use super::*;
use serde_json::json;

#[test]
fn display_log_falls_back_to_the_whole_log_when_the_filtered_model_has_none() {
    let temp = tempfile::tempdir().unwrap();
    let store = SessionStore::new(temp.path().join("oracle"));
    let created = store
        .create(
            json!({"prompt": "PUBLIC empty model log", "model": policy::DEFAULT_API_MODEL}),
            temp.path(),
            None,
        )
        .unwrap();
    let id = created["id"].as_str().unwrap();
    let models = store.directory(id).unwrap().join("models");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::write(
        models.join("public-other.json"),
        json!({"model": "public-other", "log": {"path": "models/public-other.log"}}).to_string(),
    )
    .unwrap();
    std::fs::write(models.join("public-other.log"), "PUBLIC other output\n").unwrap();
    let meta = json!({"model": policy::DEFAULT_API_MODEL});
    assert_eq!(
        store.log_for_model(id, policy::DEFAULT_API_MODEL).unwrap(),
        ""
    );

    let log = display_log(&store, id, &meta, Some(policy::DEFAULT_API_MODEL)).unwrap();
    assert!(log.contains("PUBLIC other output"), "{log:?}");
    assert_eq!(log, store.log(id).unwrap());
}
