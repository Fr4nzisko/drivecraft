use super::delta::Change;
use super::*;
use crate::browse::Section;
use crate::settings::HiddenFile;

/// A fake rclone API: it answers each request from a list of
/// (method, answer), in order.
fn fake_rclone(answers: Vec<(&'static str, u16, Value)>) -> Client {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for (method, status, body) in answers {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains(method), "{line} is not {method}");
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(v) = header.to_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let body = body.to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    Client::new(port, "pass", Duration::from_secs(5))
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dc-finder-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn files(dir: &Path) -> Arc<Files> {
    Arc::new(Files {
        id: "one".into(),
        fs: "one:".into(),
        onedrive: true,
        business: false,
        store: Mutex::new(Store::open(&dir.join("db.sqlite")).unwrap()),
        retry: Mutex::default(),
        shared: Mutex::default(),
        shortcuts: Mutex::default(),
        idle_runs: AtomicBool::new(false),
        docs_wait: Mutex::default(),
        nav_changed: AtomicBool::new(true),
        nav_seen: Mutex::default(),
    })
}

/// A connection, and the token for the request.
fn connect(dir: &Path) -> (TcpStream, String) {
    let endpoint = fs::read_to_string(dir.join(ENDPOINT)).unwrap();
    let (port, token) = endpoint.split_once(' ').unwrap();
    let port: u16 = port.parse().unwrap();
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    (stream, token.to_string())
}

/// Sends a request and gives the connection for the answer.
fn send(dir: &Path, mut request: Value) -> TcpStream {
    let (mut stream, token) = connect(dir);
    request["token"] = json!(token);
    writeln!(stream, "{request}").unwrap();
    stream
}

fn ask(dir: &Path, request: Value) -> Value {
    let stream = send(dir, request);
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn listing(entries: &[(&str, &str, bool)]) -> Value {
    let list: Vec<_> = entries
        .iter()
        .map(|(id, name, dir)| {
            json!({ "ID": id, "Name": name, "IsDir": dir, "Size": 3,
                    "ModTime": "2026-12-12T10:00:00Z", "Hashes": { "quickxor": "h" } })
        })
        .collect();
    json!({ "list": list })
}

/// "Recent" comes from the index, without a request, and nothing in the
/// sections can change or delete a file.
#[test]
fn the_sections_link_to_the_files_and_refuse_changes() {
    let dir = temp("nav");
    let client = fake_rclone(vec![(
        "operations/list",
        200,
        listing(&[("d#A", "Docs", true), ("d#B", "b.docx", false)]),
    )]);
    let server = OnDemand::start(&dir, client, |_| {}).unwrap();
    let f = files(&dir);
    let accounts = &server.shared.accounts;
    accounts.write().unwrap().insert("one".into(), f.clone());
    let ask = |mut request: Value| {
        request["account"] = json!("one");
        ask(&dir, request)
    };
    let list = |id: &str| {
        let answer = ask(json!({ "op": "list", "id": id, "after": "" }));
        answer["items"].as_array().unwrap().clone()
    };
    let top = list(ROOT);
    let nav = top.iter().find(|i| i["id"] == NAV).unwrap();
    assert_eq!((&nav["nav"], &nav["mode"]), (&json!(true), &json!("none")));
    assert_eq!(list(NAV).len(), 6);
    let recent = list("nav/recent");
    assert_eq!(recent.len(), 4);
    let word = &list("nav/recent/word")[0];
    assert_eq!(word["target"], "../../../b.docx");
    assert_eq!(
        (&word["mode"], &word["is_dir"]),
        (&json!("link"), &json!(false))
    );
    let id = word["id"].as_str().unwrap();
    for (request, code) in [
        (
            json!({ "op": "delete", "id": id, "base": "", "recursive": false }),
            "rejected",
        ),
        (
            json!({ "op": "delete", "id": NAV, "base": "", "recursive": true }),
            "rejected",
        ),
        (
            json!({ "op": "create", "parent": "nav/recent", "name": "x", "is_dir": true }),
            "denied",
        ),
        (
            json!({ "op": "modify", "id": id, "base": "h", "parent": null, "name": "c.docx",
                    "here_parent": "nav/recent/word", "here_name": "c.docx" }),
            "denied",
        ),
        (
            json!({ "op": "modify", "id": "d#B", "base": "h", "parent": NAV, "name": null,
                    "here_parent": NAV, "here_name": "b.docx" }),
            "denied",
        ),
        (json!({ "op": "mode", "id": id, "mode": "keep" }), "denied"),
        (json!({ "op": "free", "id": id }), "denied"),
        (json!({ "op": "fetch", "id": id }), "denied"),
        (json!({ "op": "restore", "id": id }), "denied"),
        (json!({ "op": "section", "id": id }), "not_found"),
    ] {
        assert_eq!(ask(request.clone())["code"], code, "{request}");
    }
    for (id, page) in [
        (NAV, Section::Home),
        ("nav/recent/word", Section::Home),
        ("nav/with", Section::SharedWithMe),
        (SHARED, Section::SharedWithMe),
        ("nav/people/1", Section::People),
    ] {
        assert_eq!(nav::page(id), Some(page));
    }
    // No request for a file that has no picture.
    let answer = ask(json!({ "op": "thumbnails", "ids": ["d#A", id, "x"], "large": false }));
    assert_eq!(answer["code"], "unreachable", "{answer}");
    let answer = ask(json!({ "op": "thumbnails", "ids": ["d#A", "x"], "large": false }));
    assert_eq!(answer["pictures"], json!({}));
    // macOS gets the sections again after a change of their icons.
    let before = f.store().get(id).unwrap().unwrap().rev;
    f.store().show_sections_again().unwrap();
    assert!(f.store().get(id).unwrap().unwrap().rev > before);
    // A file that the user hid leaves "Recent", and it stays in its folder.
    let mut account = Account {
        id: "one".into(),
        in_finder: true,
        ..Account::default()
    };
    server.set_accounts(std::slice::from_ref(&account)).unwrap();
    let hidden = HiddenFile {
        id: "D#b".into(),
        name: "b.docx".into(),
        path: "old/b.docx".into(),
    };
    account.hide_recent(hidden.clone(), true);
    server.set_accounts(std::slice::from_ref(&account)).unwrap();
    server.shared.update_nav(&f).unwrap();
    assert!(list("nav/recent/word").is_empty());
    assert!(list(ROOT).iter().any(|i| i["id"] == "d#B"));
    account.hide_recent(hidden, false);
    server.set_accounts(std::slice::from_ref(&account)).unwrap();
    server.shared.update_nav(&f).unwrap();
    assert_eq!(list("nav/recent/word").len(), 1);
    // The links are no files: not in "Recent", the modes, or the bin.
    let store = f.store();
    assert_eq!(store.newest(9, i64::MAX, |_| Some(0)).unwrap().len(), 1);
    assert!(store.places().unwrap().iter().all(|p| !is_nav(&p.id)));
    drop(store);
    f.store().remove(id).unwrap();
    assert!(f.store().gone(9).unwrap().is_empty());
}

#[test]
fn a_folder_lists_online_once_and_a_failed_listing_deletes_nothing() {
    let dir = temp("list");
    let client = fake_rclone(vec![
        (
            "operations/list",
            200,
            listing(&[("d#A", "Docs", true), ("d#B", "b.txt", false)]),
        ),
        ("operations/list", 500, json!({ "error": "no such host" })),
    ]);
    let server = OnDemand::start(&dir, client, |_| {}).unwrap();
    let f = files(&dir);
    server
        .shared
        .accounts
        .write()
        .unwrap()
        .insert("one".into(), f.clone());

    let request = json!({ "op": "list", "account": "one", "id": ROOT, "after": "" });
    let first = ask(&dir, request.clone());
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    // The files of other people: no change, and no mode for all of them.
    let shared = items.iter().find(|i| i["id"] == SHARED).unwrap();
    assert_eq!(shared["read_only"], true);
    assert!(items.iter().any(|i| i["read_only"] == false));
    for (request, code) in [
        (
            json!({ "op": "delete", "id": "shared/A/d#A", "base": "", "recursive": true }),
            "rejected",
        ),
        (
            json!({ "op": "delete", "id": SHARED, "base": "", "recursive": true }),
            "rejected",
        ),
        (
            json!({ "op": "create", "parent": "shared/A/d#A", "name": "x", "is_dir": true }),
            "denied",
        ),
        (
            json!({ "op": "modify", "id": "shared/A/d#A", "base": "h", "parent": null,
                    "name": null, "here_parent": SHARED, "here_name": "a.docx" }),
            "denied",
        ),
        (
            json!({ "op": "create", "parent": "shared/A/d#A", "name": ".DS_Store", "is_dir": false }),
            "excluded",
        ),
        (
            json!({ "op": "modify", "id": "d#B", "base": "h", "parent": SHARED, "name": null,
                    "here_parent": SHARED, "here_name": "b.txt" }),
            "denied",
        ),
        (
            json!({ "op": "mode", "id": SHARED, "mode": "keep" }),
            "denied",
        ),
    ] {
        let mut request = request;
        request["account"] = json!("one");
        assert_eq!(ask(&dir, request.clone())["code"], code, "{request}");
    }
    assert!(f.store().places().unwrap().iter().all(|p| p.id != SHARED));
    // From the database: the fake rclone has no answer with items left.
    assert_eq!(ask(&dir, request), first);

    let failed = server.shared.refresh(&f, &[ROOT.to_string()]);
    assert_eq!(code(&failed.unwrap_err()), Code::Unreachable);
    let item = ask(&dir, json!({ "op": "item", "account": "one", "id": "d#B" }));
    assert_eq!(item["item"]["name"], "b.txt");
    assert_eq!(item["item"]["version"], "h");

    let missing = ask(&dir, json!({ "op": "item", "account": "one", "id": "d#C" }));
    assert_eq!(missing["code"], "not_found");
    // Without the token, there is no answer.
    let (mut stranger, _) = connect(&dir);
    writeln!(stranger, "{}", json!({ "op": "anchor", "account": "one" })).unwrap();
    let mut nothing = String::new();
    let _ = stranger.read_to_string(&mut nothing);
    assert_eq!(nothing, "");
    let other = ask(&dir, json!({ "op": "anchor", "account": "two" }));
    assert_eq!(other["code"], "not_found");
    drop(server);
    assert!(!dir.join(ENDPOINT).exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_app_gets_the_requests_for_a_link() {
    use crate::links::Action;
    let dir = temp("link");
    let client = fake_rclone(vec![(
        "operations/list",
        200,
        listing(&[("d#B", "b.txt", false)]),
    )]);
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = Mutex::new(tx);
    let server = OnDemand::start(&dir, client, move |r| {
        if let Report::Link { id, action, .. } = r {
            tx.lock().unwrap().send((id, action)).unwrap();
        }
    })
    .unwrap();
    let accounts = &server.shared.accounts;
    accounts.write().unwrap().insert("one".into(), files(&dir));
    ask(
        &dir,
        json!({ "op": "list", "account": "one", "id": ROOT, "after": "" }),
    );
    let link = |id: &str, action: &str| {
        let request = json!({ "op": "link", "account": "one", "id": id, "action": action });
        ask(&dir, request)["ok"] == json!(true)
    };
    for (name, action) in [
        ("share", Action::Share),
        ("view", Action::View),
        ("path", Action::Path),
    ] {
        assert!(link("d#B", name));
        assert_eq!(rx.recv().unwrap(), ("d#B".to_string(), action));
    }
    assert!(link(ROOT, "view"));
    // The window "Share" gets an answer, but not for these items.
    for id in ["d#C", SHARED, "nav"] {
        let request = json!({ "op": "share_info", "account": "one", "id": id });
        assert_eq!(ask(&dir, request)["ok"], json!(false), "{id}");
    }
    let shared = &server.shared;
    let account = Account {
        id: "one".into(),
        provider: "onedrive".into(),
        ..Account::default()
    };
    shared.all.write().unwrap().push(account);
    let root = ask(
        &dir,
        json!({ "op": "share_info", "account": "one", "id": ROOT }),
    );
    assert!(root["message"].as_str().unwrap().contains("top folder"));
    let strange = json!({ "op": "share_info", "path": "/etc/hosts" });
    assert!(
        ask(&dir, strange)["message"]
            .as_str()
            .unwrap()
            .contains("does not sync")
    );
    // An item that Finder does not know, and the mode "online".
    assert!(!link("d#C", "share"));
    assert!(!link("d#B", "online"));
    drop(server);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_the_folders_of_a_real_change_are_listed_again() {
    let dir = temp("delta");
    let f = files(&dir);
    let put = |folder: &str, items: &[(&str, &str, bool)]| {
        let items = listing(items)["list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| entry(folder, "", e).unwrap())
            .collect();
        let mut store = f.store();
        let started = store.begin_listing().unwrap();
        store
            .apply(&[Listing {
                folder: folder.into(),
                started,
                items,
            }])
            .unwrap();
    };
    put(ROOT, &[("d#A", "Docs", true), ("d#B", "Music", true)]);
    put("d#A", &[("d#F", "f.txt", false)]);
    let change = |id: &str, parent: &str, name: Option<&str>, is_dir| Change {
        id: id.into(),
        parent: parent.into(),
        name: name.map(String::from),
        is_dir,
        size: Some(9),
        mtime: None,
    };
    let folders = |changes: &[Change]| changed_folders(&f.store(), "d#ROOT", changes).unwrap();
    // A changed file, and the folder above it without a change of its own.
    assert_eq!(
        folders(&[
            change("d#A", "d#ROOT", Some("Docs"), true),
            change("d#F", "d#A", Some("f.txt"), false),
        ]),
        ["d#a"]
    );
    // The size of that folder changes, only once. A file gets its size from
    // the listing of its folder.
    let sizes = [
        change("d#A", "d#ROOT", Some("Docs"), true),
        change("d#F", "d#A", Some("f.txt"), false),
    ];
    let before = f.store().anchor().unwrap();
    assert!(folder_sizes(&mut f.store(), &sizes).unwrap());
    let (changed, _, _) = f.store().changes(&before, 10).unwrap().unwrap();
    assert_eq!((changed.len(), changed[0].size), (1, 9));
    assert_eq!(changed[0].id, "d#A");
    assert!(!folder_sizes(&mut f.store(), &sizes).unwrap());
    // A renamed folder, and a file that Finder never saw.
    assert_eq!(
        folders(&[
            change("d#A", "d#ROOT", Some("Papers"), true),
            change("d#X", "d#B", Some("x"), false),
        ]),
        [ROOT]
    );
    // A delete does not always have a parent.
    assert_eq!(folders(&[change("d#F", "", None, false)]), ["d#a"]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_ended_sign_in_has_its_own_code() {
    assert_eq!(code(&anyhow!("oauth2: invalid_grant")), Code::SignIn);
    assert_eq!(code(&anyhow!("timeout")), Code::Unreachable);
    assert_eq!(code(&not_found().context("more")), Code::NotFound);
}

/// With the real rclone and a local folder as the "cloud".
/// DRIVECRAFT_TEST_RCLONE=<path> cargo test -p drivecraft-core real_rclone -- --ignored
#[test]
#[ignore]
fn real_rclone() {
    let binary = std::env::var("DRIVECRAFT_TEST_RCLONE").unwrap();
    let dir = temp("real");
    let cloud = dir.join("cloud");
    fs::create_dir_all(cloud.join("Docs/Work")).unwrap();
    fs::write(cloud.join("Docs/a.txt"), "hello").unwrap();
    fs::write(dir.join("rclone.conf"), "[one]\ntype = local\n").unwrap();
    let rc = crate::rclone::Rclone::start(
        Path::new(&binary),
        &dir.join("rclone.conf"),
        &dir.join("cache"),
        &dir.join("log"),
        &dir.join("session"),
        &[],
    )
    .unwrap();
    let server = OnDemand::start(&dir, rc.client(), |_| {}).unwrap();
    let f = Arc::new(Files {
        id: "one".into(),
        fs: format!("one:{}/", cloud.display()),
        onedrive: false,
        business: false,
        store: Mutex::new(Store::open(&dir.join("db.sqlite")).unwrap()),
        retry: Mutex::default(),
        shared: Mutex::default(),
        shortcuts: Mutex::default(),
        idle_runs: AtomicBool::new(false),
        docs_wait: Mutex::default(),
        nav_changed: AtomicBool::new(true),
        nav_seen: Mutex::default(),
    });
    let shared = server.shared.clone();
    shared
        .accounts
        .write()
        .unwrap()
        .insert("one".into(), f.clone());
    let list = |id: &str| {
        ask(
            &dir,
            json!({"op":"list","account":"one","id":id,"after":""}),
        )
    };
    assert_eq!(list(ROOT)["items"][0]["id"], "path:Docs");
    assert_eq!(list("path:Docs")["items"].as_array().unwrap().len(), 2);
    let anchor = f.store().anchor().unwrap();

    let fetch = |id: &str| {
        let stream = send(&dir, json!({"op":"fetch","account":"one","id":id}));
        let last = BufReader::new(stream).lines().last().unwrap().unwrap();
        serde_json::from_str::<Value>(&last).unwrap()
    };
    // The content follows the answer, and the staging folder is empty again.
    let stream = send(
        &dir,
        json!({"op":"fetch","account":"one","id":"path:Docs/a.txt"}),
    );
    let mut reader = BufReader::new(stream);
    let answer = loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        if answer["ok"].is_boolean() {
            break answer;
        }
    };
    assert_eq!(answer["bytes"], 5);
    let mut content = String::new();
    reader.read_to_string(&mut content).unwrap();
    assert_eq!(content, "hello");
    assert_eq!(fs::read_dir(dir.join(STAGING)).unwrap().count(), 0);

    // Online: a file is gone, a file is new.
    fs::remove_file(cloud.join("Docs/a.txt")).unwrap();
    fs::write(cloud.join("Docs/b.txt"), "new").unwrap();
    assert_eq!(fetch("path:Docs/a.txt")["code"], "not_found");
    let changes = ask(
        &dir,
        json!({"op":"changes","account":"one","anchor":anchor}),
    );
    assert_eq!(changes["deleted"], json!(["path:Docs/a.txt"]));
    assert_eq!(changes["items"][0]["name"], "b.txt");

    // The whole cloud folder is gone: an error, no deletes.
    fs::remove_dir_all(&cloud).unwrap();
    assert!(!shared.update(&f).unwrap_or(false));
    assert!(f.store().get("path:Docs").unwrap().is_some());
    drop(server);
    drop(rc);
    fs::remove_dir_all(&dir).unwrap();
}

/// The changes of the user, with the real rclone and a local folder as the
/// "cloud". Each step that could lose data has its check.
/// DRIVECRAFT_TEST_RCLONE=<path> cargo test -p drivecraft-core real_changes -- --ignored
#[test]
#[ignore]
fn real_changes() {
    let binary = std::env::var("DRIVECRAFT_TEST_RCLONE").unwrap();
    let dir = temp("changes");
    let cloud = dir.join("cloud");
    fs::create_dir_all(cloud.join("Docs")).unwrap();
    fs::write(cloud.join("Docs/a.txt"), "first").unwrap();
    fs::write(dir.join("rclone.conf"), "[one]\ntype = local\n").unwrap();
    let rc = crate::rclone::Rclone::start(
        Path::new(&binary),
        &dir.join("rclone.conf"),
        &dir.join("cache"),
        &dir.join("log"),
        &dir.join("session"),
        &[],
    )
    .unwrap();
    let conflicts = Arc::new(Mutex::new(Vec::new()));
    let seen = conflicts.clone();
    let server = OnDemand::start(&dir, rc.client(), move |report| {
        if let Report::Conflict { name, .. } = report {
            seen.lock().unwrap().push(name);
        }
    })
    .unwrap();
    let f = Arc::new(Files {
        id: "one".into(),
        fs: format!("one:{}/", cloud.display()),
        onedrive: false,
        business: false,
        store: Mutex::new(Store::open(&dir.join("db.sqlite")).unwrap()),
        retry: Mutex::default(),
        shared: Mutex::default(),
        shortcuts: Mutex::default(),
        idle_runs: AtomicBool::new(false),
        docs_wait: Mutex::default(),
        nav_changed: AtomicBool::new(true),
        nav_seen: Mutex::default(),
    });
    let accounts = &server.shared.accounts;
    accounts.write().unwrap().insert("one".into(), f.clone());

    let finish = |stream: TcpStream| -> Value {
        for line in BufReader::new(stream).lines() {
            let answer: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if answer["ok"].is_boolean() {
                return answer;
            }
        }
        panic!("no answer");
    };
    let call = |mut request: Value, content: Option<&str>| -> Value {
        request["account"] = json!("one");
        if let Some(content) = content {
            request["size"] = json!(content.len());
            request["mtime"] = json!(1_700_000_000_000_i64);
        }
        let mut stream = send(&dir, request);
        stream
            .write_all(content.unwrap_or_default().as_bytes())
            .unwrap();
        finish(stream)
    };
    let create = |parent: &str, name: &str, content: Option<&str>| {
        call(
            json!({"op":"create","parent":parent,"name":name,"is_dir":content.is_none()}),
            content,
        )
    };
    // `change`: "name" or "parent".
    let modify = |item: &Value, change: Value, content: Option<&str>| {
        let mut request = json!({"op":"modify","id":item["id"],"base":item["version"],
            "here_parent":item["parent"],"here_name":item["name"]});
        for (key, value) in change.as_object().unwrap() {
            request[key] = value.clone();
        }
        call(request, content)
    };
    let delete = |item: &Value, recursive: bool| {
        call(
            json!({"op":"delete","id":item["id"],"base":item["version"],"recursive":recursive}),
            None,
        )
    };
    let read = |path: &str| fs::read_to_string(cloud.join(path)).unwrap();
    let names = |folder: &str| -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(cloud.join(folder))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    call(json!({"op":"list","id":ROOT,"after":""}), None);
    let list = call(json!({"op":"list","id":"path:Docs","after":""}), None);
    let a = list["items"][0].clone();

    // A normal save. The same request again (macOS got no answer) is no conflict.
    let saved = modify(&a, json!({}), Some("second!"));
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(read("Docs/a.txt"), "second!");
    assert_eq!(saved["item"]["mtime"], 1_700_000_000_000_i64);
    assert_eq!(saved["refetch"], false);
    assert_eq!(modify(&a, json!({}), Some("second!"))["ok"], true);
    assert_eq!(names("Docs"), ["a.txt"]);
    // Other content with the same size and the same time is a change too.
    let saved = modify(&saved["item"], json!({}), Some("third!!"));
    assert_eq!(read("Docs/a.txt"), "third!!");

    // Both sides changed: both stay, and macOS gets the online one.
    fs::write(cloud.join("Docs/a.txt"), "from the web").unwrap();
    let a = saved["item"].clone();
    let both = modify(&a, json!({}), Some("from this Mac"));
    assert_eq!(both["refetch"], true, "{both}");
    assert_eq!(names("Docs"), ["a.conflict1.txt", "a.txt"]);
    assert_eq!(read("Docs/a.txt"), "from the web");
    assert_eq!(read("Docs/a.conflict1.txt"), "from this Mac");
    assert_eq!(*conflicts.lock().unwrap(), ["a.conflict1.txt"]);
    modify(&a, json!({}), Some("from this Mac"));
    assert_eq!(names("Docs").len(), 2);
    let a = both["item"].clone();

    // A new file never replaces a file that has its name.
    let new = create("path:Docs", "a.txt", Some("other"));
    assert_eq!(new["item"]["name"], "a.conflict2.txt");
    assert_eq!(read("Docs/a.txt"), "from the web");
    // An empty file, and a folder that exists.
    assert_eq!(create("path:Docs", "empty", Some(""))["item"]["size"], 0);
    let work = create("path:Docs", "Work", None)["item"].clone();
    assert_eq!(create("path:Docs", "Work", None)["item"], work);
    // An earlier try made the folder after this try looked: it is the same
    // folder. A file with the name is not.
    let free = |name: &str| {
        let shared = &server.shared;
        shared
            .free_name(&f, "path:Docs", "Docs", name, true, None)
            .unwrap()
    };
    assert_eq!(free("Work"), "Work");
    assert_eq!(free("a.txt"), "a.txt.conflict1");
    // Finder also gets the later changes of a folder that this Mac made.
    fs::write(cloud.join("Docs/Work/web.txt"), "web").unwrap();
    assert!(server.shared.update(&f).unwrap());
    assert!(f.store().get("path:Docs/Work/web.txt").unwrap().is_some());
    fs::remove_file(cloud.join("Docs/Work/web.txt")).unwrap();
    assert_eq!(create(ROOT, ".DS_Store", Some("x"))["code"], "excluded");
    assert_eq!(modify(&a, json!({"name":"~$a"}), None)["code"], "denied");
    assert_eq!(create(ROOT, "../x", Some("x"))["ok"], false);
    assert_eq!(create("path:Gone", "x", Some("x"))["code"], "not_found");

    // Content that stops before its end changes nothing.
    let mut stream = send(
        &dir,
        json!({"op":"modify","account":"one","id":a["id"],"base":a["version"],
            "here_parent":"path:Docs","here_name":"a.txt","size":1000}),
    );
    stream.write_all(b"half").unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(finish(stream)["code"], "unreachable");
    assert_eq!(read("Docs/a.txt"), "from the web");
    assert!(f.retry.lock().unwrap().is_some());

    // A new name and a move. A name that another file has stays with it.
    let b = modify(&a, json!({"name":"b.txt"}), None)["item"].clone();
    assert_eq!(read("Docs/b.txt"), "from the web");
    assert!(f.retry.lock().unwrap().is_none());
    let b = modify(&b, json!({"name":"B.txt"}), None)["item"].clone();
    assert!(names("Docs").contains(&"B.txt".to_string()), "{b}");
    let b = modify(&b, json!({"name":"empty"}), None)["item"].clone();
    assert_eq!(b["name"], "empty.conflict1");
    assert_eq!(read("Docs/empty"), "");
    let b = modify(
        &b,
        json!({"parent":work["id"],"name":"b.txt"}),
        Some("moved"),
    );
    let b = b["item"].clone();
    assert_eq!(read("Docs/Work/b.txt"), "moved");
    let work = modify(&work, json!({"parent":ROOT,"name":"Job"}), None)["item"].clone();
    assert_eq!(read("Job/b.txt"), "moved");
    let work = modify(&work, json!({"name":"JOB"}), None)["item"].clone();
    assert!(names("").contains(&"JOB".to_string()), "{work}");
    assert_eq!(read("JOB/b.txt"), "moved");

    // A file that is gone online comes back when the user saves it.
    let list = call(json!({"op":"list","id":work["id"],"after":""}), None);
    let b2 = list["items"][0].clone();
    assert_eq!(b2["name"], b["name"]);
    fs::remove_file(cloud.join("JOB/b.txt")).unwrap();
    let back = modify(&b2, json!({}), Some("saved again"));
    assert_eq!(back["ok"], true, "{back}");
    assert_eq!(read("JOB/b.txt"), "saved again");

    // A delete removes only the version that the user had.
    let b = back["item"].clone();
    fs::write(cloud.join("JOB/b.txt"), "newer online").unwrap();
    assert_eq!(delete(&b, false)["code"], "rejected");
    assert_eq!(read("JOB/b.txt"), "newer online");
    assert_eq!(delete(&work, false)["code"], "not_empty");
    let b = call(json!({"op":"item","id":b["id"]}), None)["item"].clone();
    assert_eq!(delete(&b, false)["ok"], true);
    assert_eq!(delete(&b, false)["ok"], true);
    assert_eq!(names("JOB").len(), 0);
    assert_eq!(delete(&work, false)["ok"], true);
    assert_eq!(
        delete(&json!({"id":ROOT,"version":""}), true)["code"],
        "rejected"
    );
    assert_eq!(
        delete(&json!({"id":"path:Docs","version":""}), true)["ok"],
        true
    );
    assert!(names("").is_empty());
    assert_eq!(fs::read_dir(dir.join(STAGING)).unwrap().count(), 0);

    // The cloud is gone: macOS keeps the change, and tries again.
    fs::remove_dir_all(&cloud).unwrap();
    fs::write(&cloud, "").unwrap();
    assert_eq!(create(ROOT, "x.txt", Some("x"))["code"], "unreachable");
    drop(server);
    drop(rc);
    fs::remove_dir_all(&dir).unwrap();
}

/// "Free up space" for a folder removes its copy, but not the copies of the
/// folders inside that must stay on this Mac.
#[test]
fn a_kept_folder_inside_keeps_its_copy() {
    let dir = std::env::temp_dir().join(format!("drivecraft-free-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("Docs/Work")).unwrap();
    fs::create_dir_all(dir.join("Docs/Old")).unwrap();
    fs::create_dir_all(dir.join("Photos")).unwrap();
    let mut store = Store::open(&dir.join("items.sqlite")).unwrap();
    for (parent, id, name) in [
        (ROOT, "a", "Docs"),
        (ROOT, "b", "Photos"),
        ("a", "c", "Work"),
        ("a", "d", "Old"),
        // Not on this Mac.
        ("a", "e", "Online"),
    ] {
        store
            .put(&Item {
                id: id.into(),
                parent: parent.into(),
                name: name.into(),
                is_dir: true,
                size: 0,
                mtime: 0,
                version: String::new(),
                rev: 0,
                deleted: false,
            })
            .unwrap();
    }
    let free = |store: &Store, id: &str| {
        let mut ids = free_items(store, &dir, id).unwrap();
        ids.sort();
        ids
    };
    assert_eq!(free(&store, "a"), ["a"]);
    assert_eq!(free(&store, ROOT), ["a", "b"]);
    store.set_mode("c", Mode::Keep).unwrap();
    assert_eq!(free(&store, "a"), ["d"]);
    assert_eq!(free(&store, ROOT), ["b", "d"]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn changes_wait_for_downloads() {
    let priority = Arc::new(Priority::default());
    // No download: no wait.
    let start = Instant::now();
    priority.wait(Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(1));
    // A change waits until the download ends.
    let fetching = priority.fetch();
    let waiter = priority.clone();
    let change = thread::spawn(move || {
        let start = Instant::now();
        waiter.wait(Duration::from_secs(30));
        start.elapsed()
    });
    thread::sleep(Duration::from_millis(300));
    drop(fetching);
    let waited = change.join().unwrap();
    assert!(waited >= Duration::from_millis(250), "{waited:?}");
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    // A download that never ends stops a change only for the limit.
    let _fetching = priority.fetch();
    let start = Instant::now();
    priority.wait(Duration::from_millis(200));
    assert!(start.elapsed() >= Duration::from_millis(200));
}

#[test]
fn one_change_of_an_item_at_a_time() {
    let busy = Arc::new(Busy::default());
    let first = busy.hold("one\nid".into());
    // A different item does not wait.
    drop(busy.hold("one\nother".into()));
    let order = Arc::new(Mutex::new(Vec::new()));
    let (b, o) = (busy.clone(), order.clone());
    let second = thread::spawn(move || {
        let _holding = b.hold("one\nid".into());
        o.lock().unwrap().push("second");
    });
    thread::sleep(Duration::from_millis(200));
    order.lock().unwrap().push("first");
    drop(first);
    second.join().unwrap();
    assert_eq!(*order.lock().unwrap(), ["first", "second"]);
    // The case of a name does not matter online.
    let create = |name: &str| Request::Create {
        account: "one".into(),
        parent: "P".into(),
        name: name.into(),
        is_dir: true,
    };
    assert_eq!(create("Location").target(), create("location").target());
}
