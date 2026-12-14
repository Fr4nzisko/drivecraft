//! Pause, resume, stop, and speed limits, with the real rclone and an SFTP
//! server on this computer. Everything is in a temporary home folder, so the
//! accounts of the user are safe.
//!
//! ```text
//! DRIVECRAFT_TEST_RCLONE=/path/to/rclone \
//!     cargo test -p drivecraft-core --test sync_control -- --ignored
//! ```
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivecraft_core::{Account, ChangeKind, Command, EngineHandle, Event, Settings, Traffic};

const MB: usize = 1024 * 1024;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits for an event that `found` accepts, and gives its value.
fn wait<T>(engine: &EngineHandle, what: &str, mut found: impl FnMut(&Event) -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Ok(event) = engine.rx.recv_timeout(Duration::from_secs(1)) {
            match &event {
                Event::Fatal(e) => panic!("{e}"),
                Event::Error { text, .. } => println!("error: {text}"),
                Event::Log { text, .. } => println!("log: {text}"),
                _ => {}
            }
            if let Some(value) = found(&event) {
                return value;
            }
        }
    }
    panic!("no event in 60 seconds: {what}");
}

fn finished(engine: &EngineHandle) {
    wait(engine, "the end of the sync", |e| match e {
        Event::SyncFinished { ok, message, .. } => {
            assert!(ok, "{message}");
            assert!(!message.contains("failed"));
            Some(())
        }
        Event::Log { text, .. } => {
            assert!(!text.contains("full resync"), "{text}");
            None
        }
        _ => None,
    });
}

/// Waits until a file transfers.
fn transfers(engine: &EngineHandle) {
    wait(engine, "a transfer", |e| match e {
        Event::SyncProgress { current, .. } if !current.is_empty() => Some(()),
        _ => None,
    });
}

fn stopped(engine: &EngineHandle) {
    wait(engine, "the stop", |e| {
        assert!(!matches!(e, Event::SyncFinished { .. }));
        matches!(e, Event::SyncStopped { .. }).then_some(())
    });
}

/// The highest speeds in `time`.
fn speeds(engine: &EngineHandle, time: Duration) -> (u64, u64) {
    let end = Instant::now() + time;
    let mut max = (0, 0);
    while Instant::now() < end {
        if let Ok(Event::Traffic(t)) = engine.rx.recv_timeout(Duration::from_millis(200)) {
            max = (max.0.max(t.upload_speed), max.1.max(t.download_speed));
        }
    }
    max
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .map(|e| {
            (
                e.file_name().into_string().unwrap(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    all.sort();
    all
}

fn names(dir: &Path) -> Vec<String> {
    files(dir).into_iter().map(|(n, _)| n).collect()
}

fn write(file: PathBuf, seed: usize, size: usize) {
    let data: Vec<u8> = (0..size).map(|i| (i * 31 + i / 251 + seed) as u8).collect();
    fs::write(file, data).unwrap();
}

#[test]
#[ignore = "needs rclone; run on demand"]
fn pause_stop_and_limits_keep_all_files() {
    let rclone = std::env::var("DRIVECRAFT_TEST_RCLONE").expect("DRIVECRAFT_TEST_RCLONE");
    let home = std::env::temp_dir().join(format!("dc-sync-control-{}", std::process::id()));
    let (local, server) = (home.join("DriveCraft/Test"), home.join("server"));
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&server).unwrap();
    let home = home.canonicalize().unwrap();
    let local = local.canonicalize().unwrap();
    // SAFETY: this is the only test of this program, and no thread runs yet.
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("XDG_DATA_HOME");
    }
    assert!(Settings::dir().starts_with(&home));
    fs::create_dir_all(Settings::dir()).unwrap();

    let port = std::net::TcpListener::bind("127.0.0.1:0")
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
        // The limits of an earlier run apply to the new rclone.
        upload_limit: 300 * 1024,
        download_limit: 200 * 1024,
        accounts: vec![Account {
            id: "test".into(),
            name: "Test".into(),
            provider: "sftp".into(),
            local_dir: local.clone(),
            ..Account::default()
        }],
        ..Settings::default()
    }
    .save()
    .unwrap();

    for i in 0..3 {
        write(local.join(format!("up{i}")), i, 3 * MB);
        write(server.join(format!("down{i}")), 100 + i, 3 * MB);
    }
    let start = || drivecraft_core::spawn(Arc::new(|| {}), None);
    let mut engine = start();

    // ----- the limits, and a change of them during a sync
    transfers(&engine);
    let (up, down) = speeds(&engine, Duration::from_secs(8));
    println!("limited: {up} {down}");
    assert!(
        up < 400 * 1024 && down < 300 * 1024,
        "the limit does not apply: {up} {down}"
    );
    assert!(up + down > 0);

    // ----- a stop of the first sync (a resync)
    engine.send(Command::Pause);
    stopped(&engine);
    assert_eq!(names(&local).iter().filter(|n| n.contains("up")).count(), 3);
    engine.send(Command::SetLimits {
        upload: 0,
        download: 0,
    });
    engine.send(Command::Resume);
    let mut last = Traffic::default();
    wait(&engine, "the end of the first sync", |e| {
        if let Event::Traffic(t) = e {
            last = *t;
        }
        match e {
            Event::SyncFinished { ok, message, .. } => {
                assert!(ok, "{message}");
                Some(())
            }
            _ => None,
        }
    });
    assert_eq!(files(&local), files(&server));
    assert!(last.total_uploaded > 0 && last.total_downloaded > 0);
    assert_eq!((last.upload_speed, last.download_speed), (0, 0));

    // ----- a pause of a normal sync, with deletes on both sides
    let change = |n: usize| {
        for i in 0..6 {
            write(local.join(format!("new-up{n}-{i}")), 10 * n + i, 2 * MB);
            write(server.join(format!("new-down{n}-{i}")), 50 * n + i, 2 * MB);
        }
        fs::remove_file(local.join(format!("up{n}"))).unwrap();
        fs::remove_file(server.join(format!("down{n}"))).unwrap();
    };
    let check = |n: usize| {
        assert_eq!(files(&local), files(&server));
        let names = names(&local);
        assert!(!names.contains(&format!("up{n}")), "a delete came back");
        assert!(!names.contains(&format!("down{n}")), "a delete came back");
        assert!(names.contains(&format!("new-up{n}-5")));
        assert!(names.contains(&format!("new-down{n}-5")));
        assert!(
            !names
                .iter()
                .any(|f| f.contains("conflict") || f.contains("partial")),
            "{names:?}"
        );
    };
    change(0);
    engine.send(Command::SetLimits {
        upload: 2 * MB as u64,
        download: 2 * MB as u64,
    });
    engine.send(Command::SyncNow);
    transfers(&engine);
    std::thread::sleep(Duration::from_millis(1500));
    engine.send(Command::Pause);
    stopped(&engine);
    // Nothing runs during the pause.
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        if let Ok(e) = engine.rx.recv_timeout(Duration::from_millis(200)) {
            assert!(!matches!(e, Event::SyncProgress { .. }), "{e:?}");
        }
    }
    engine.send(Command::SetLimits {
        upload: 0,
        download: 0,
    });
    engine.send(Command::Resume);
    finished(&engine);
    check(0);

    // ----- a stop, then a restart of DriveCraft, then the next sync
    change(1);
    engine.send(Command::SetLimits {
        upload: 2 * MB as u64,
        download: 2 * MB as u64,
    });
    engine.send(Command::SyncNow);
    transfers(&engine);
    engine.send(Command::StopSync);
    stopped(&engine);
    engine.shutdown();
    let saved = Settings::load().unwrap();
    assert_eq!(
        (saved.upload_limit, saved.download_limit),
        (2 * MB as u64, 2 * MB as u64)
    );
    let mut engine = start();
    let history = wait(&engine, "the history", |e| match e {
        Event::History(h) => Some(h.clone()),
        _ => None,
    });
    assert!(!history.is_empty() && history.iter().all(|h| h.error.is_none()));
    finished(&engine);
    check(1);

    // ----- a stop at the start of a sync
    change(2);
    engine.send(Command::SyncNow);
    wait(&engine, "the start", |e| {
        matches!(e, Event::SyncProgress { .. }).then_some(())
    });
    engine.send(Command::StopSync);
    stopped(&engine);
    engine.send(Command::SyncNow);
    let mut kinds = Vec::new();
    wait(&engine, "the last sync", |e| match e {
        Event::FilesChanged { changes, .. } => {
            kinds.extend(changes.iter().map(|c| (c.kind, c.path.clone())));
            None
        }
        Event::SyncFinished { ok, message, .. } => {
            assert!(ok, "{message}");
            Some(())
        }
        _ => None,
    });
    check(2);
    assert!(kinds.contains(&(ChangeKind::Uploaded, "new-up2-0".into())));
    assert!(kinds.contains(&(ChangeKind::Downloaded, "new-down2-0".into())));
    assert!(kinds.contains(&(ChangeKind::DeletedOnline, "up2".into())));
    assert!(kinds.contains(&(ChangeKind::DeletedHere, "down2".into())));
    assert_eq!(kinds.len(), 14, "{kinds:?}");

    // ----- stops at many moments: one of them is at the start of the copies,
    // where rclone skips them and reports a success
    engine.send(Command::SetLimits {
        upload: MB as u64,
        download: MB as u64,
    });
    for i in 0..6 {
        write(local.join(format!("new-up3-{i}")), 30 + i, 4 * MB);
        write(server.join(format!("new-down3-{i}")), 150 + i, 4 * MB);
    }
    fs::write(local.join("new-up1-1"), "a change here").unwrap();
    fs::write(server.join("new-down1-1"), "a change there").unwrap();
    fs::remove_file(local.join("new-up1-0")).unwrap();
    fs::remove_file(server.join("new-down1-0")).unwrap();
    for i in 0..16 {
        engine.send(Command::SyncNow);
        wait(&engine, "the start", |e| {
            matches!(e, Event::SyncProgress { .. }).then_some(())
        });
        std::thread::sleep(Duration::from_millis(40 * i));
        engine.send(Command::StopSync);
        stopped(&engine);
    }
    engine.send(Command::SetLimits {
        upload: 0,
        download: 0,
    });
    engine.send(Command::SyncNow);
    finished(&engine);
    assert_eq!(files(&local), files(&server));
    let all = names(&local);
    for gone in ["new-up1-0", "new-down1-0"] {
        assert!(!all.contains(&gone.to_string()), "a delete came back");
    }
    for i in 0..6 {
        assert!(all.contains(&format!("new-up3-{i}")));
        assert!(all.contains(&format!("new-down3-{i}")));
    }
    assert!(!all.iter().any(|f| f.contains("conflict")), "{all:?}");
    assert_eq!(
        fs::read(server.join("new-up1-1")).unwrap(),
        b"a change here"
    );
    assert_eq!(
        fs::read(local.join("new-down1-1")).unwrap(),
        b"a change there"
    );
    assert!(!all.iter().any(|f| f.contains("partial")), "{all:?}");

    // ----- "Free Up Space": the files go online first, then the copy goes
    fs::create_dir_all(local.join("Folder/Sub")).unwrap();
    write(local.join("Folder/a"), 1, MB);
    engine.send(Command::SetKeep {
        account: "test".into(),
        path: "Folder".into(),
        keep: true,
    });
    engine.send(Command::SyncNow);
    finished(&engine);
    assert!(server.join("Folder/a").is_file());
    // A file that did not sync yet, and a pause: nothing goes before the sync.
    write(local.join("Folder/Sub/new"), 2, MB);
    engine.send(Command::Pause);
    engine.send(Command::FreeUpSpace(vec![
        local.join("Folder"),
        local.clone(),
        home.clone(),
    ]));
    std::thread::sleep(Duration::from_secs(3));
    assert!(local.join("Folder/Sub/new").is_file());
    engine.send(Command::Resume);
    let end = Instant::now() + Duration::from_secs(60);
    while local.join("Folder").exists() {
        assert!(Instant::now() < end, "the local copy stays");
        let _ = engine.rx.recv_timeout(Duration::from_millis(200));
    }
    finished(&engine);
    assert!(!local.join("Folder").exists());
    assert!(server.join("Folder/a").is_file());
    assert!(server.join("Folder/Sub/new").is_file());
    assert!(local.join("new-up3-0").is_file());

    // ----- "Always Keep on This Device" for a folder that syncs in part
    engine.send(Command::SetKeep {
        account: "test".into(),
        path: "Folder/Sub".into(),
        keep: true,
    });
    engine.send(Command::SyncNow);
    finished(&engine);
    assert!(local.join("Folder/Sub/new").is_file());
    assert!(!local.join("Folder/a").exists());
    engine.send(Command::AlwaysKeep(vec![local.join("Folder")]));
    let end = Instant::now() + Duration::from_secs(60);
    while !local.join("Folder/a").exists() {
        assert!(Instant::now() < end, "the folder is not complete");
        let _ = engine.rx.recv_timeout(Duration::from_millis(200));
    }
    finished(&engine);

    // ----- "Free Up Space" for a folder that syncs in part
    engine.send(Command::FreeUpSpace(vec![local.join("Folder/Sub")]));
    finished(&engine);
    assert!(!local.join("Folder/Sub").exists());
    assert!(local.join("Folder/a").is_file());
    assert!(server.join("Folder/Sub/new").is_file());
    engine.shutdown();
    fs::remove_dir_all(&home).unwrap();
}
