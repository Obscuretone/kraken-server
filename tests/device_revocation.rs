#![cfg(feature = "owner-link")]
//! Real paired TLS and WebSocket, with a private, inert owner that keeps streams open.
use kraken::desktop_bridge::{Operation, Request};
use kraken::owner_link::{Link, OwnerListener, PairingCode, create_named_code};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn stream(link: &Link, path: &Path) -> io::Result<BufReader<UnixStream>> {
    let mut socket = UnixStream::connect(link.socket())?;
    socket.set_read_timeout(Some(Duration::from_secs(4)))?;
    serde_json::to_writer(
        &socket,
        &Request {
            version: 1,
            operation: Operation::OwnerHello {
                workspace: path.into(),
            },
        },
    )?;
    socket.write_all(b"\n")?;
    let mut reader = BufReader::new(socket);
    let mut hello = String::new();
    reader.read_line(&mut hello)?;
    assert!(
        hello.contains("fixture-owner"),
        "viewer did not reach fixture owner"
    );
    Ok(reader)
}

#[test]
fn disown_cuts_live_streams_and_survives_a_fresh_listener() -> io::Result<()> {
    let root = Scratch(
        Path::new("/tmp")
            .canonicalize()?
            .join(kraken::claude_store::new_session_id()?),
    );
    fs::DirBuilder::new().mode(0o700).create(&root.0)?;
    let pairing = root.0.join("pair");
    assert!(
        Command::new("python3")
            .arg("-B")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/protobuf_pairing.py"))
            .arg(&pairing)
            .status()?
            .success()
    );
    let config = pairing.join("server.json");
    let mut body: serde_json::Value = serde_json::from_slice(&fs::read(&config)?)?;
    body["device_only"] = true.into();
    fs::write(&config, serde_json::to_vec(&body)?)?;
    let local = root.0.join("owner.sock");
    let listener = UnixListener::bind(&local)?;
    fs::set_permissions(&local, fs::Permissions::from_mode(0o600))?;
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if stop_rx.try_recv().is_ok() {
                break;
            }
            thread::spawn(move || {
                let mut client = BufReader::new(client);
                let mut line = String::new();
                if client.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if client
                    .get_mut()
                    .write_all(b"{\"type\":\"hello\",\"engine\":\"fixture-owner\"}\n")
                    .is_err()
                {
                    return;
                }
                let mut byte = [0];
                while client.read_exact(&mut byte).is_ok() {
                    if client.get_mut().write_all(&byte).is_err() {
                        break;
                    }
                }
            });
        }
    });
    let owner = OwnerListener::bind(&config, &local, false)?;
    assert!(
        Link::connect(&pairing.join("viewer.json"), None).is_err(),
        "device-only profile accepted a shared token"
    );
    let pair = |name: &str| -> io::Result<_> {
        let code = create_named_code(&config, &root.0, None, Some(name))?;
        let device = PairingCode::parse(&code)?.redeem(&root.0.join("viewers"))?;
        Ok((code, device.config))
    };
    let (code, lost) = pair("Lost Mac")?;
    let (_, kept) = pair("Trusted Mac")?;
    let a = Link::connect(&lost, None)?;
    let b = Link::connect(&kept, None)?;
    let mut first = stream(&a, &root.0)?;
    let mut second = stream(&a, &root.0)?;
    let mut trusted = stream(&b, &root.0)?;
    let admin = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_kraken-server"))
            .arg("devices")
            .arg(&config)
            .args(args)
            .output()
    };
    let list = admin(&["list"])?;
    assert!(list.status.success());
    let devices: Vec<serde_json::Value> = serde_json::from_slice(&list.stdout)?;
    assert_eq!(devices.len(), 2);
    let id = devices.iter().find(|d| d["name"] == "Lost Mac").unwrap()["id"]
        .as_str()
        .unwrap();
    assert!(!admin(&["disown", &id[..5]])?.status.success());
    assert!(admin(&["disown", id])?.status.success());
    assert!(admin(&["disown", id])?.status.success());
    for reader in [&mut first, &mut second] {
        let mut b = [0];
        match reader.read(&mut b) {
            Ok(0) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                ) =>
            {
                ()
            }
            other => panic!("lost device kept live access: {other:?}"),
        }
    }
    trusted.get_mut().write_all(b"T")?;
    let mut response = [0];
    trusted.read_exact(&mut response)?;
    assert_eq!(&response, b"T");
    assert!(Link::connect(&lost, None).is_err());
    assert!(
        PairingCode::parse(&code)?
            .redeem(&root.0.join("viewers"))
            .is_err()
    );
    drop(owner);
    let replacement = OwnerListener::bind(&config, &local, false)?;
    assert!(Link::connect(&lost, None).is_err());
    drop(stream(&Link::connect(&kept, None)?, &root.0)?);
    drop(replacement);
    stop_tx.send(()).unwrap();
    let _ = UnixStream::connect(&local)?;
    worker.join().unwrap();
    Ok(())
}
