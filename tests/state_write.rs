//! Exercise a real short write without changing limits for other tests.
#![cfg(target_os = "linux")]

use hive_api::state_file::write_json_atomic;
use std::process::Command;

#[tokio::test]
async fn short_write_preserves_previous_state() {
    const CHILD: &str = "HIVE_TEST_LIMITED_WRITER";
    if std::env::var_os(CHILD).is_none() {
        // Limit only the child. Ignore SIGXFSZ so the writer sees an I/O error.
        let result = Command::new("sh")
            .args(["-c", r#"trap "" XFSZ && ulimit -f 1 && exec "$1" --exact "$2""#, "sh"])
            .arg(std::env::current_exe().unwrap())
            .arg(std::thread::current().name().unwrap())
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(result.status.success(), "limited writer failed: {result:?}");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("triage.json");
    let original = serde_json::json!({"revision": 7});
    write_json_atomic(&path, &original).await.unwrap();
    let saved = std::fs::read(&path).unwrap();
    let result = write_json_atomic(&path, &"x".repeat(4096)).await;
    let after = std::fs::read(&path).unwrap();
    assert_eq!(after.len(), saved.len(), "a partial file replaced the saved state");
    assert_eq!(after, saved);
    assert!(result.is_err(), "the caller must see the failed write");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "temporary file left behind");
}
