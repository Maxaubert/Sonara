//! The built `sonarad` does not keep the folder it was started from: a hook
//! starts it in the session's project folder, and on Windows a process
//! holds its working folder open, so the project could not be deleted or
//! renamed for as long as the runtime ran.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Runtime {
    dir: PathBuf,
    child: Child,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn started(home: &Path) -> bool {
    home.join("runtime.json").is_file()
}

#[test]
fn the_folder_sonarad_was_started_from_can_be_removed_while_it_runs() {
    let dir = std::env::temp_dir().join(format!("sonarad-cwd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    // Relative paths are still taken from the folder it was started from.
    let child = Command::new(env!("CARGO_BIN_EXE_sonarad"))
        .args(["--engine", "fake", "--system", "fake", "--keys", "fake"])
        .args(["--output", "wav:../wav", "--idle-exit", "60"])
        .env("SONARA_HOME", "../home")
        .current_dir(&project)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start sonarad");
    let mut rt = Runtime { dir, child };
    let end = Instant::now() + Duration::from_secs(20);
    while !started(&rt.dir.join("home")) {
        assert!(Instant::now() < end, "sonarad wrote no runtime.json");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(rt.dir.join("wav").is_dir(), "the output folder");
    std::fs::remove_dir(&project).expect("the project folder is not held");
    assert!(rt.child.try_wait().unwrap().is_none(), "still running");
}
