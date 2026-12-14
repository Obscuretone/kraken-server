#[path = "fixtures/provider_environment.rs"]
mod provider_environment;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_diagnostics_omit_credentials(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(provider_environment::CREDENTIAL));
    }
}

#[test]
fn doctor_requires_both_providers_and_stops_the_app_server() {
    let project = Path::new(env!("CARGO_MANIFEST_DIR"));
    let scratch =
        Scratch(std::env::temp_dir().join(format!("kraken-doctor-{}", std::process::id())));
    fs::create_dir(&scratch.0).unwrap();
    let marker = scratch.0.join("signed-in");
    fs::write(&marker, "fixture").unwrap();
    let mut doctor = Command::new(env!("CARGO_BIN_EXE_kraken-server"));
    doctor
        .args(["--doctor", "--workspace"])
        .arg(&scratch.0)
        .arg("--codex")
        .arg(project.join("tests/fake_server.py"))
        .arg("--claude")
        .arg(project.join("tests/fake_claude.py"))
        .env("CLAUDE_CONFIG_DIR", &scratch.0)
        .env_remove("CODEX_CLIENT_VISUAL_FIXTURE");
    provider_environment::require_isolation(&mut doctor, &scratch.0).unwrap();

    let success = doctor.output().unwrap();
    assert_diagnostics_omit_credentials(&success);
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    let output = String::from_utf8(success.stdout).unwrap();
    assert!(output.contains("Claude Code signed in"));
    let pid: libc::pid_t = output
        .lines()
        .find_map(|line| line.strip_prefix("Codex App Server ready (ChatGPT, PID "))
        .and_then(|line| line.strip_suffix(')'))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);

    fs::remove_file(marker).unwrap();
    let signed_out = doctor.output().unwrap();
    assert_diagnostics_omit_credentials(&signed_out);
    assert!(!signed_out.status.success());
    assert!(String::from_utf8_lossy(&signed_out.stderr).contains("Claude Code is signed out"));
}
