//! Re-execute just one libtest case when it needs the process-wide resolver.
//! The parent owns cleanup, including when a child assertion fails.
use std::path::PathBuf;

/// In the parent, finish the case after checking the child result.
/// In the child, return its private store for preparing fixtures.
macro_rules! isolated_home {
    () => {
        match $crate::test_home::child_home() {
            Some(home) => home,
            None => return,
        }
    };
}
pub(crate) use isolated_home;

pub(crate) fn child_home() -> Option<PathBuf> {
    let thread = std::thread::current();
    let name = thread.name().expect("named test");
    if std::env::var("AICX_HOME_TEST_CHILD").as_deref() == Ok(name) {
        let home = PathBuf::from(std::env::var_os("AICX_HOME").unwrap());
        assert!(home.starts_with(std::env::temp_dir()));
        return Some(home);
    }
    let home = std::env::temp_dir().join(format!(
        "aicx-test-{}-{:?}",
        std::process::id(),
        thread.id()
    ));
    std::fs::create_dir(&home).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--format", "pretty"])
        .env("AICX_HOME_TEST_CHILD", name)
        .env("AICX_HOME", &home)
        // Sources are found below HOME. Never count the sessions of whoever
        // runs the tests.
        .env("HOME", home.join("user"))
        .output();
    if home.exists() {
        std::fs::remove_dir_all(&home).unwrap();
    }
    let output = output.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name}: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    None
}
