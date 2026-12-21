//! What the phone page does with a sent message and its Attention list, run for real:
//! `tests/phone_page.js` takes the code out of `src/serve/web.html` and runs it in node against a
//! stand-in DOM and dashboard.
//!
//! Needs `node` on PATH. Without it the test is skipped with a message, except in CI, where a
//! missing node is a failure (the runner images ship it).

use std::process::Command;

#[test]
fn the_phone_pages_script_behaves() {
    if Command::new("node").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "node is not installed: the CI runner must have it for this test"
        );
        eprintln!("skipped: node is not installed");
        return;
    }
    let root = env!("CARGO_MANIFEST_DIR");
    let out = Command::new("node")
        .arg(format!("{root}/tests/phone_page.js"))
        .arg(format!("{root}/src/serve/web.html"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    // The count line too: a test left waiting ends node quietly, with success.
    assert!(
        out.status.success() && said.contains(" passed, 0 failed"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
