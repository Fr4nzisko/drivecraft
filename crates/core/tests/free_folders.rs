//! The user switches off folders while they download. It uses the real rclone
//! and an SFTP server on this computer. Everything is in a temporary home
//! folder, so the accounts of the user are safe.
//!
//! ```text
//! DRIVECRAFT_TEST_RCLONE=/path/to/rclone \
//!     cargo test -p drivecraft-core --test free_folders -- --ignored
//! ```
#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivecraft_core::{Account, Command, EngineHandle, Event, Settings};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait<T>(engine: &EngineHandle, what: &str, mut found: impl FnMut(&Event) -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(90);
    while Instant::now() < end {
        if let Ok(event) = engine.rx.recv_timeout(Duration::from_millis(200)) {
            match &event {
                Event::Fatal(e) | Event::Error { text: e, .. } => println!("error: {e}"),
                Event::Log { text, .. } => println!("log: {text}"),
                _ => {}
            }
            if let Some(value) = found(&event) {
                return value;
            }
        }
    }
    panic!("no event: {what}");
}

/// Waits for the end of a sync. Returns true when it was a full resync.
fn finished(engine: &EngineHandle) -> bool {
    let mut resync = false;
    wait(engine, "the end of the sync", |e| match e {
        Event::SyncProgress { text, .. } => {
            resync |= text.contains("full sync");
            None
        }
        Event::SyncFinished { ok, message, .. } => {
            assert!(ok, "{message}");
            Some(())
        }
        _ => None,
    });
    resync
}

fn count(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, Iterator::count)
}

#[test]
#[ignore = "needs rclone; run on demand"]
fn a_switched_off_folder_stops_at_once_and_loses_nothing() {
    let rclone = std::env::var("DRIVECRAFT_TEST_RCLONE").expect("DRIVECRAFT_TEST_RCLONE");
    let home = std::env::temp_dir().join(format!("dc-free-folders-{}", std::process::id()));
    fs::create_dir_all(home.join("DriveCraft/Test")).unwrap();
    fs::create_dir_all(home.join("server")).unwrap();
    let home = home.canonicalize().unwrap();
    let (local, server) = (home.join("DriveCraft/Test"), home.join("server"));
    // SAFETY: this is the only test of this program, and no thread runs yet.
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("XDG_DATA_HOME");
    }
    assert!(Settings::dir().starts_with(&home));
    fs::create_dir_all(Settings::dir()).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _server = Server(
        Process::new(&rclone)
            .args(["serve", "sftp"])
            .arg(&server)
            .args(["--config", "/dev/null", "--no-auth"])
            .args(["--dir-cache-time", "0s", "--addr"])
            .arg(format!("127.0.0.1:{port}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fs::write(
        Settings::rclone_config_file(),
        format!(
            "[test]\ntype = sftp\nhost = 127.0.0.1\nport = {port}\nuser = u\nshell_type = none\n"
        ),
    )
    .unwrap();
    Settings {
        rclone_path: rclone,
        check_updates: false,
        download_limit: 2 * 1024 * 1024,
        accounts: vec![Account {
            id: "test".into(),
            name: "Test".into(),
            provider: "sftp".into(),
            local_dir: local.clone(),
            pinned: ["DD".to_string()].into(),
            ..Account::default()
        }],
        ..Settings::default()
    }
    .save()
    .unwrap();

    // 80 MB in folders that nobody needs, 4 MB in the one that stays.
    let others = ["Alpha", "Café", "Delta", "Tango"];
    for folder in others {
        fs::create_dir_all(server.join("DD").join(folder).join("Empty")).unwrap();
        for i in 0..20 {
            let data = vec![i as u8; 1024 * 1024];
            fs::write(server.join(format!("DD/{folder}/{i}.bin")), data).unwrap();
        }
    }
    fs::create_dir_all(server.join("DD/Sierra")).unwrap();
    for i in 0..4 {
        let data = vec![i as u8; 1024 * 1024];
        fs::write(server.join(format!("DD/Sierra/{i}.bin")), data).unwrap();
    }
    let mut engine = drivecraft_core::spawn(Arc::new(|| {}), None);
    let set = |path: &str, keep: bool| {
        engine.send(Command::SetKeep {
            account: "test".into(),
            path: path.into(),
            keep,
        });
    };
    let got = || -> usize {
        others
            .iter()
            .map(|f| count(&local.join("DD").join(f)))
            .sum()
    };

    // ----- during the first download
    wait(&engine, "some files", |_| (got() >= 8).then_some(()));
    // A file that only this computer has.
    fs::write(local.join("DD/Delta/mine.txt"), "mine").unwrap();
    let start = Instant::now();
    for folder in others {
        set(&format!("DD/{folder}"), false);
    }
    wait(&engine, "the free space", |_| (got() == 0).then_some(()));
    println!("free after {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(20));
    for folder in others {
        assert!(!local.join("DD").join(folder).exists(), "{folder}");
    }
    finished(&engine);
    assert_eq!(count(&local.join("DD/Sierra")), 4);
    assert_eq!(got(), 0, "a download started again");
    assert_eq!(fs::read(server.join("DD/Delta/mine.txt")).unwrap(), b"mine");
    for folder in others {
        assert!(count(&server.join("DD").join(folder)) >= 21, "{folder}");
    }
    let sync = || {
        engine.send(Command::SyncAccount("test".into()));
        finished(&engine)
    };
    sync();

    // ----- without a running sync: the other folders keep their state
    for d in ["Docs/Old", "Docs/Work"] {
        fs::create_dir_all(server.join(d)).unwrap();
        for f in ["a.txt", "b.txt", "c.txt"] {
            fs::write(server.join(d).join(f), "first").unwrap();
        }
    }
    set("Docs", true);
    finished(&engine);
    assert!(!sync());
    // Not synced yet: a delete and a change here, and a change online.
    fs::remove_file(local.join("Docs/Work/a.txt")).unwrap();
    fs::write(local.join("Docs/Old/b.txt"), "changed here").unwrap();
    fs::write(server.join("Docs/Old/c.txt"), "changed online").unwrap();
    set("Docs/Old", false);
    assert!(!finished(&engine), "no full resync");
    assert!(!local.join("Docs/Old").exists());
    assert_eq!(
        fs::read(server.join("Docs/Old/b.txt")).unwrap(),
        b"changed here"
    );
    assert_eq!(
        fs::read(server.join("Docs/Old/c.txt")).unwrap(),
        b"changed online"
    );
    assert!(server.join("Docs/Old/a.txt").exists());
    assert!(!server.join("Docs/Work/a.txt").exists(), "a delete is lost");
    assert!(local.join("Docs/Work/b.txt").exists());
    assert!(!sync());
    assert_eq!(count(&server.join("Docs/Old")), 3);

    // ----- a file that changed on both sides: both versions stay
    fs::write(server.join("Docs/Work/b.txt"), "version online").unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    fs::write(local.join("Docs/Work/b.txt"), "version of this computer").unwrap();
    set("Docs/Work", false);
    // The first sync makes the second version, the next one removes the copy.
    wait(&engine, "the removal", |_| {
        (!local.join("Docs/Work").exists()).then_some(())
    });
    finished(&engine);
    let mut versions: Vec<String> = fs::read_dir(server.join("Docs/Work"))
        .unwrap()
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    versions.sort();
    assert_eq!(
        versions,
        ["first", "version of this computer", "version online"]
    );
    assert_eq!(count(&local.join("DD/Sierra")), 4);

    // ----- files in the root: each one has a switch
    for name in ["same.txt", "edited.txt", "both.txt", "stays.txt"] {
        fs::write(server.join(name), "first").unwrap();
    }
    sync();
    assert_eq!(fs::read(local.join("same.txt")).unwrap(), b"first");
    let set_file = |name: &str, keep: bool| {
        engine.send(Command::SetKeepFile {
            account: "test".into(),
            name: name.into(),
            keep,
        });
    };
    let gone = |name: &str| {
        wait(&engine, "the removal of a file", |_| {
            (!local.join(name).exists()).then_some(())
        });
    };
    // No change: the copy goes, the file stays online, without a resync.
    set_file("same.txt", false);
    assert!(!finished(&engine), "no full resync");
    assert!(!local.join("same.txt").exists());
    // A change that is only here uploads first.
    fs::write(local.join("edited.txt"), "changed here").unwrap();
    set_file("edited.txt", false);
    finished(&engine);
    assert!(!local.join("edited.txt").exists());
    // A change on both sides: both versions stay online.
    fs::write(server.join("both.txt"), "version online").unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    fs::write(local.join("both.txt"), "version of this computer").unwrap();
    set_file("both.txt", false);
    gone("both.txt");
    finished(&engine);
    sync();
    assert_eq!(fs::read(server.join("same.txt")).unwrap(), b"first");
    assert_eq!(
        fs::read(server.join("edited.txt")).unwrap(),
        b"changed here"
    );
    let mut versions: Vec<String> = fs::read_dir(&server)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().starts_with("both"))
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    versions.sort();
    assert_eq!(versions, ["version of this computer", "version online"]);
    for name in ["same.txt", "edited.txt", "both.txt"] {
        assert!(!local.join(name).exists(), "{name} came back");
    }
    assert!(local.join("stays.txt").exists());
    // On again: it downloads.
    set_file("edited.txt", true);
    wait(&engine, "the download", |_| {
        local.join("edited.txt").exists().then_some(())
    });
    finished(&engine);
    assert_eq!(fs::read(local.join("edited.txt")).unwrap(), b"changed here");

    engine.shutdown();
    let _ = fs::remove_dir_all(&home);
}
