use crate::{App, conversation::ThreadSession, threads::Threads};

pub fn threads_mut(app: &mut App) -> &mut Threads {
    &mut app.threads
}

pub fn focused_session_mut(app: &mut App) -> Option<&mut ThreadSession> {
    app.conversation.focused_session_mut()
}

pub fn git(working_dir: &std::path::Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(working_dir)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub fn git_repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet"]);
    for (key, value) in [
        ("user.name", "t2code tests"),
        ("user.email", "tests@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        git(directory.path(), &["config", key, value]);
    }
    std::fs::write(directory.path().join("file.txt"), "committed\n").unwrap();
    std::fs::create_dir(directory.path().join("src")).unwrap();
    std::fs::write(directory.path().join("src/file.txt"), "source\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "--quiet", "-m", "initial"]);
    directory
}
