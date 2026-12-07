use super::*;

#[test]
fn an_inspection_attempt_whose_parent_is_gone_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let store = SessionStore::new(home.path());
    let attempt = json!({"version":1,"role":"browser-provider-attempt"});
    let id = store
        .create(
            json!({"prompt":"PUBLIC attempt","providerAttempt":attempt}),
            home.path(),
            None,
        )
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    store
        .update(&id, |_| {
            Ok(Some(
                json!({"browser":{"attempt":{"parentId":"public-missing-parent"}}}),
            ))
        })
        .unwrap();
    let saved = store.require(&id).unwrap();
    assert!(crate::browser_attempt::internal(&saved));
    let error = source_metadata(&store, &id).unwrap_err();
    assert!(!format!("{error:#}").contains("has no parent"), "{error:#}");
}
