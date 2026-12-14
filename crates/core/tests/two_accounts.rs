//! One account that does not get an answer from its server does not stop
//! another account. It uses the real rclone and servers on this computer.
//! Everything is in a temporary home folder, so the accounts of the user are
//! safe.
//!
//! ```text
//! DRIVECRAFT_TEST_RCLONE=/path/to/rclone \
//!     cargo test -p drivecraft-core --test two_accounts -- --ignored
//! ```
#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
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

fn wait<T>(
    engine: &EngineHandle,
    seconds: u64,
    what: &str,
    mut found: impl FnMut(&Event) -> Option<T>,
) -> T {
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        if let Ok(event) = engine.rx.recv_timeout(Duration::from_millis(200)) {
            if let Event::Fatal(e) | Event::Error { text: e, .. } = &event {
                println!("error: {e}");
            }
            if let Some(value) = found(&event) {
                return value;
            }
        }
    }
    panic!("no event in {seconds} seconds: {what}");
}

#[test]
#[ignore = "needs rclone; run on demand"]
fn a_stuck_account_does_not_stop_another_one() {
    let rclone = std::env::var("DRIVECRAFT_TEST_RCLONE").expect("DRIVECRAFT_TEST_RCLONE");
    let home = std::env::temp_dir().join(format!("dc-two-accounts-{}", std::process::id()));
    let server = home.join("server");
    for dir in ["DriveCraft/Stuck", "DriveCraft/Good", "server/Docs/Work"] {
        fs::create_dir_all(home.join(dir)).unwrap();
    }
    let home = home.canonicalize().unwrap();
    // SAFETY: this is the only test of this program, and no thread runs yet.
    unsafe {
        std::env::set_var("HOME", &home);
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("XDG_DATA_HOME");
    }
    assert!(Settings::dir().starts_with(&home));
    fs::create_dir_all(Settings::dir()).unwrap();

    // It accepts connections (the backlog) and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_port = silent.local_addr().unwrap().port();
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
    let remote = |name: &str, port: u16| {
        format!(
            "[{name}]\ntype = sftp\nhost = 127.0.0.1\nport = {port}\nuser = u\nshell_type = none\n"
        )
    };
    fs::write(
        Settings::rclone_config_file(),
        remote("stuck", silent_port) + &remote("good", port),
    )
    .unwrap();
    let account = |id: &str, dir: &str| Account {
        id: id.into(),
        name: dir.into(),
        provider: "sftp".into(),
        local_dir: home.join("DriveCraft").join(dir),
        ..Account::default()
    };
    Settings {
        rclone_path: rclone,
        check_updates: false,
        accounts: vec![
            account("stuck", "Stuck"),
            Account {
                pinned: ["Área/2026/DD".to_string()].into(),
                ..account("good", "Good")
            },
        ],
        ..Settings::default()
    }
    .save()
    .unwrap();
    fs::write(server.join("online.txt"), "online").unwrap();
    // Only one subfolder is selected. Its folders have no files.
    for d in ["2020", "2026/BB/Deep", "2026/DD/Client/Reports", "2026/EE"] {
        fs::create_dir_all(server.join("Área").join(d)).unwrap();
    }
    fs::write(server.join("Área/2020/old.txt"), "old").unwrap();
    let good = home.join("DriveCraft/Good");
    fs::write(good.join("here.txt"), "here").unwrap();

    let start = Instant::now();
    let mut engine = drivecraft_core::spawn(Arc::new(|| {}), None);
    // The folders show, also in the account that gets no answer: its request
    // does not stop the engine.
    for (account, path) in [("stuck", ""), ("good", ""), ("good", "Docs")] {
        engine.send(Command::ListDir {
            account: account.into(),
            path: path.into(),
        });
    }
    let (mut folders, mut synced, mut stuck) = (Vec::new(), false, false);
    wait(
        &engine,
        20,
        "the folders, the good sync, and the stuck sync",
        |e| {
            match e {
                Event::Dir {
                    account,
                    path,
                    result,
                } if account == "good" => folders.push((path.clone(), result.clone().unwrap())),
                Event::SyncFinished {
                    account,
                    ok,
                    message,
                } => {
                    assert_eq!(account, "good", "{message}");
                    assert!(ok, "{message}");
                    synced = true;
                }
                Event::SyncProgress { account, .. } => stuck |= account == "stuck",
                _ => {}
            }
            (synced && stuck && folders.len() == 2).then_some(())
        },
    );
    println!("the good account: {:?}", start.elapsed());
    folders.sort_by(|a, b| a.0.cmp(&b.0));
    // The list of the root has the files that are in no folder too.
    assert!(folders[0].1.files.iter().any(|f| f.name == "online.txt"));
    let names: Vec<_> = folders.into_iter().map(|(p, l)| (p, l.folders)).collect();
    assert_eq!(
        names,
        [
            (String::new(), vec!["Docs".to_string(), "Área".to_string()]),
            ("Docs".to_string(), vec!["Work".to_string()])
        ]
    );
    assert_eq!(fs::read(good.join("online.txt")).unwrap(), b"online");
    assert_eq!(fs::read(server.join("here.txt")).unwrap(), b"here");

    // The other one still runs: a second sync of the good account is free too.
    fs::write(good.join("later.txt"), "later").unwrap();
    engine.send(Command::SyncAccount("good".into()));
    stuck = false;
    wait(&engine, 20, "the second sync", |e| match e {
        Event::SyncProgress { account, .. } => {
            stuck |= account == "stuck";
            None
        }
        Event::SyncFinished { account, ok, .. } => (account == "good" && *ok).then_some(()),
        _ => None,
    });
    assert!(stuck, "both syncs must run at the same time");
    assert!(server.join("later.txt").exists());

    let area = good.join("Área/2026");
    assert!(area.join("DD/Client/Reports").is_dir());
    assert!(!area.join("CO").exists() && !area.join("SV").exists());
    assert!(!good.join("Área/2020").exists() && !good.join("Docs").exists());

    // New and removed folders sync in both directions.
    let synced = || {
        engine.send(Command::SyncAccount("good".into()));
        wait(&engine, 20, "a sync", |e| match e {
            Event::SyncFinished { account, ok, .. } => (account == "good" && *ok).then_some(()),
            _ => None,
        });
    };
    fs::create_dir(area.join("DD/New here")).unwrap();
    fs::remove_dir(server.join("Área/2026/DD/Client/Reports")).unwrap();
    synced();
    assert!(server.join("Área/2026/DD/New here").is_dir());
    assert!(!area.join("DD/Client/Reports").exists() && area.join("DD/Client").is_dir());

    // A folder inside a synced folder goes: online, it stays. A local
    // change of the folder uploads first.
    fs::create_dir_all(server.join("Área/2026/DD/Big/Deep")).unwrap();
    fs::write(server.join("Área/2026/DD/Big/Deep/b.txt"), "b").unwrap();
    synced();
    assert!(area.join("DD/Big/Deep/b.txt").exists());
    fs::write(area.join("DD/Big/new.txt"), "new").unwrap();
    engine.send(Command::SetKeep {
        account: "good".into(),
        path: "Área/2026/DD/Big".into(),
        keep: false,
    });
    synced();
    assert!(!area.join("DD/Big").exists() && area.join("DD/Client").is_dir());
    assert!(server.join("Área/2026/DD/Big/new.txt").exists());
    synced();
    assert!(!area.join("DD/Big").exists());
    assert!(server.join("Área/2026/DD/Big/Deep/b.txt").exists());
    // On again: the files come back.
    engine.send(Command::SetKeep {
        account: "good".into(),
        path: "Área/2026/DD/Big".into(),
        keep: true,
    });
    synced();
    assert!(area.join("DD/Big/new.txt").exists());

    // A switched-off folder stays online, and no empty folder stays here.
    engine.send(Command::SetKeep {
        account: "good".into(),
        path: "Área/2026/DD".into(),
        keep: false,
    });
    synced();
    assert!(!good.join("Área").exists());
    assert!(server.join("Área/2026/DD/New here").is_dir());
    assert!(server.join("Área/2026/DD/Client").is_dir());
    assert!(server.join("Área/2026/BB/Deep").is_dir());
    assert!(server.join("Área/2020/old.txt").exists());

    // A stop ends the stuck sync, and no rclone of a sync stays.
    engine.send(Command::StopSync);
    wait(&engine, 30, "the stop", |e| {
        matches!(e, Event::SyncStopped { account } if account == "stuck").then_some(())
    });
    let sessions = || {
        fs::read_dir(Settings::dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("rclone-session-"))
            .count()
    };
    assert_eq!(sessions(), 0);
    engine.shutdown();
    let _ = fs::remove_dir_all(&home);
}
