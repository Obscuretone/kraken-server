use kraken::desktop_bridge::{Operation, Reply, call};
use serde_json::Value;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::Duration;

const PRIVATE: &str = "private-diagnostic-fixture-marker";

#[test]
fn retains_transport_failures_and_receipts_without_the_wire_contents() -> io::Result<()> {
    let root = PathBuf::from("/tmp")
        .canonicalize()?
        .join(kraken::claude_store::new_session_id()?);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "capture_transport_diagnostics",
            "--ignored",
            "--nocapture",
        ])
        .env("KRAKEN_COMMUNICATION_LOG_DIR", &root)
        .status()?;
    assert!(status.success());
    let raw = fs::read_to_string(root.join("communication.jsonl"))?;
    assert!(!raw.contains(PRIVATE));
    let records: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 6);
    assert_eq!(records[0]["operation"], "stop");
    assert_eq!(records[0]["request"], records[1]["request"]);
    assert_eq!(records[1]["operation"], "receipt");
    let reasons: Vec<_> = records
        .iter()
        .map(|record| record["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        [
            "request_failed",
            "timeout",
            "invalid_data",
            "disconnected",
            "owner_changed",
            "unknown_request"
        ]
    );
    assert!(
        records
            .iter()
            .all(|record| record["unix_ms"].as_u64().is_some_and(|time| time > 0))
    );
    Ok(())
}

#[test]
#[ignore = "run in an isolated process by the communication log test"]
fn capture_transport_diagnostics() -> io::Result<()> {
    let root = PathBuf::from(std::env::var_os("KRAKEN_COMMUNICATION_LOG_DIR").unwrap());
    let path = root.join("owner.sock");
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let writer = thread::spawn(move || -> io::Result<()> {
        let replies = [
            Some(format!(
                "{{\"type\":\"request_failed\",\"message\":\"{PRIVATE}\"}}\n"
            )),
            None,
            Some(format!("malformed {PRIVATE}\n")),
            Some(String::new()),
            Some("{\"type\":\"engine_changed\"}\n".to_owned()),
            Some("{\"type\":\"unknown_request\"}\n".to_owned()),
        ];
        for reply in replies {
            let (mut connection, _) = listener.accept()?;
            let mut request = String::new();
            BufReader::new(&mut connection).read_line(&mut request)?;
            if let Some(reply) = reply {
                connection.write_all(reply.as_bytes())?;
            } else {
                thread::sleep(Duration::from_millis(3_250));
            }
        }
        Ok(())
    });
    let receipt = || Operation::Receipt {
        engine: PRIVATE.into(),
        request_id: PRIVATE.into(),
    };
    let stopped = call(
        &path,
        Operation::Stop {
            engine: PRIVATE.into(),
            request_id: PRIVATE.into(),
            workspace: root.clone(),
            thread: PRIVATE.into(),
            turn_id: PRIVATE.into(),
        },
    )?;
    assert!(matches!(stopped, Reply::RequestFailed { .. }));
    assert!(matches!(
        call(&path, receipt()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ));
    assert_eq!(
        call(&path, receipt()).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        call(&path, receipt()).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert!(matches!(call(&path, receipt())?, Reply::EngineChanged));
    assert!(matches!(call(&path, receipt())?, Reply::UnknownRequest));
    writer.join().unwrap()?;
    kraken::communication_log::flush();
    Ok(())
}
