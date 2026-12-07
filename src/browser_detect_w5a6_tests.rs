#![cfg(target_os = "linux")]

use super::{Environment, candidates, chrome_with, executable};
use std::{cell::Cell, fs, os::unix::fs::PermissionsExt, path::PathBuf};

#[test]
fn installed_browsers_come_after_overrides_and_before_fixed_candidates() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("PUBLIC-bin");
    fs::create_dir(&bin).unwrap();
    let browser = bin.join("google-chrome");
    fs::write(&browser, "").unwrap();
    fs::set_permissions(&browser, fs::Permissions::from_mode(0o700)).unwrap();
    let mut environment = Environment::from_iter([
        ("HOME".into(), home.path().to_str().unwrap().into()),
        ("PATH".into(), bin.to_str().unwrap().into()),
    ]);

    let registered = PathBuf::from("/PUBLIC/registered/chrome");
    assert_eq!(
        chrome_with(&environment, |seen| {
            assert_eq!(seen, &environment);
            Some(registered.clone())
        }),
        Some(registered.clone())
    );

    // Without a registered browser the fixed candidates decide; the PATH one is executable.
    let fallback = candidates(&environment)
        .into_iter()
        .find(|path| executable(path));
    assert!(fallback.is_some());
    assert_eq!(chrome_with(&environment, |_| None), fallback);

    let consulted = Cell::new(false);
    environment.insert("CHROME_PATH".into(), browser.to_str().unwrap().into());
    assert_eq!(
        chrome_with(&environment, |_| {
            consulted.set(true);
            Some(registered)
        }),
        Some(browser)
    );
    assert!(!consulted.get());
}
