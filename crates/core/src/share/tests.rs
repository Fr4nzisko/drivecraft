use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc::{Receiver, channel};

fn item(name: &str, personal: bool, is_dir: bool) -> Item {
    Item {
        name: name.into(),
        url: "https://x/item".into(),
        is_dir,
        personal,
    }
}

fn options(scope: Scope, role: Role) -> Options {
    Options {
        scope,
        role,
        people: String::new(),
        message: String::new(),
        send: false,
        expires: None,
        password: String::new(),
    }
}

fn time(text: &str) -> Timestamp {
    text.parse().unwrap()
}

/// A fake Graph. It answers the requests in order, and gives their first line
/// and their body.
fn graph(answers: Vec<(u16, Value)>) -> (Online, Receiver<(String, Value)>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for (status, body) in answers {
            let mut reader = BufReader::new(listener.accept().unwrap().0);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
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
            let mut sent = vec![0; length];
            reader.read_exact(&mut sent).unwrap();
            let first = first.trim_end_matches(" HTTP/1.1\r\n").to_string();
            let sent = serde_json::from_slice(&sent).unwrap_or(Value::Null);
            tx.send((first, sent)).unwrap();
            let body = body.to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (Online::fake(address), rx)
}

fn online_item(name: &str, drive: &str) -> (u16, Value) {
    let item = json!({ "name": name, "webUrl": "https://x/item",
        "parentReference": { "driveType": drive } });
    (200, item)
}

#[test]
fn an_item_has_only_the_settings_that_onedrive_allows() {
    use Role::*;
    assert_eq!(item("a.docx", true, false).roles(), [Edit, View]);
    assert_eq!(
        item("a.docx", false, false).roles(),
        [Edit, Review, View, Block]
    );
    assert_eq!(item("a.mp4", false, false).roles(), [Edit, View, Block]);
    assert_eq!(item("Folder.docx", false, true).roles(), [Edit, View]);
    assert!(
        !item("a", true, false)
            .scopes()
            .contains(&Scope::Organization)
    );
}

#[test]
fn the_settings_become_a_request() {
    let now = time("2026-12-13T12:00:00Z");
    let work = item("a.docx", false, false);
    let home = item("a.docx", true, false);

    let o = options(Scope::Organization, Role::Edit);
    assert_eq!(
        plan(&work, &o, now).unwrap(),
        Plan::Link {
            beta: false,
            body: json!({ "type": "edit", "scope": "organization" })
        }
    );
    let mut o = options(Scope::Anyone, Role::View);
    o.password = "secret".into();
    o.expires = Some(time("2026-12-20T05:59:59Z"));
    let body = json!({ "type": "view", "scope": "anonymous", "password": "secret",
        "expirationDateTime": "2026-12-20T05:59:59Z" });
    for (item, beta) in [(&work, true), (&home, false)] {
        let body = body.clone();
        assert_eq!(plan(item, &o, now).unwrap(), Plan::Link { beta, body });
    }

    let mut o = options(Scope::People, Role::Block);
    o.people = "a@x.com; b@y.org\n".into();
    let recipients = json!([{ "email": "a@x.com" }, { "email": "b@y.org" }]);
    assert_eq!(
        plan(&work, &o, now).unwrap(),
        Plan::Link {
            beta: true,
            body: json!({ "type": "blocksDownload", "scope": "users",
                "recipients": recipients, "sendNotification": false })
        }
    );
    o.role = Role::View;
    let invite = |send: bool| {
        json!({ "recipients": recipients, "requireSignIn": true,
            "sendInvitation": send, "roles": ["read"] })
    };
    assert_eq!(plan(&home, &o, now).unwrap(), Plan::Invite(invite(false)));
    o.send = true;
    o.message = " Hello ".into();
    let mut body = invite(true);
    body["message"] = json!("Hello");
    assert_eq!(plan(&work, &o, now).unwrap(), Plan::Invite(body));
    // An invitation of a work account has no date, and a link has no message.
    o.expires = Some(time("2026-12-20T00:00:00Z"));
    assert!(plan(&work, &o, now).is_err());
    o.message.clear();
    assert!(matches!(
        plan(&work, &o, now).unwrap(),
        Plan::Link { beta: true, .. }
    ));
    assert!(matches!(plan(&home, &o, now).unwrap(), Plan::Invite(_)));
}

#[test]
fn wrong_settings_send_no_request() {
    let now = time("2026-12-13T12:00:00Z");
    let work = item("a.mp4", false, false);
    let home = item("a.mp4", true, false);
    let fails = |item: &Item, o: &Options| assert!(plan(item, o, now).is_err(), "{o:?}");
    fails(&home, &options(Scope::Organization, Role::View));
    fails(&home, &options(Scope::Anyone, Role::Block));
    fails(&work, &options(Scope::Anyone, Role::Review));
    fails(&work, &options(Scope::People, Role::View));
    let mut o = options(Scope::Organization, Role::View);
    o.password = "x".into();
    fails(&work, &o);
    let mut o = options(Scope::Anyone, Role::View);
    o.expires = Some(now);
    fails(&work, &o);
    for people in ["Ana", "@x.com", "a@x", "a@b@c.com", "a@x.com Ana"] {
        let mut o = options(Scope::People, Role::View);
        o.people = people.into();
        fails(&work, &o);
    }
    let mut o = options(Scope::Existing, Role::View);
    o.people = "a@x.com".into();
    o.send = true;
    fails(&work, &o);
}

#[test]
fn a_link_has_the_settings_of_the_window() {
    let link = json!({ "id": "p1", "roles": ["read"], "hasPassword": true,
        "expirationDateTime": "2099-01-02T00:00:00Z",
        "link": { "type": "view", "scope": "anonymous", "webUrl": "https://1drv.ms/x" } });
    let (online, sent) = graph(vec![online_item("a.mp4", "business"), (201, link)]);
    let mut o = options(Scope::Anyone, Role::View);
    o.password = "secret".into();
    o.expires = Some(time("2099-01-02T00:00:00Z"));
    let answer = create(&online, &o).unwrap();
    assert_eq!(answer["link"]["url"], "https://1drv.ms/x");
    assert_eq!(answer["link"]["scope"], "anyone");
    assert_eq!(answer["link"]["password"], true);
    assert!(
        sent.recv()
            .unwrap()
            .0
            .starts_with("GET /v1.0/drives/D/items/I?")
    );
    let (line, body) = sent.recv().unwrap();
    assert_eq!(line, "POST /beta/drives/D/items/I/createLink");
    assert_eq!(body["password"], "secret");
}

#[test]
fn a_link_that_allows_more_does_not_stay() {
    let link = |id: &str, kind: &str| {
        json!({ "id": id, "roles": ["read"],
            "link": { "type": kind, "scope": "anonymous", "webUrl": "https://1drv.ms/x" } })
    };
    // No password in the answer: the new link goes away.
    let (online, sent) = graph(vec![
        online_item("a.mp4", "personal"),
        (201, link("a!b/c", "view")),
        (204, Value::Null),
    ]);
    let mut o = options(Scope::Anyone, Role::View);
    o.password = "secret".into();
    let e = create(&online, &o).unwrap_err().to_string();
    assert!(e.contains("removed the new link"), "{e}");
    let last = sent.iter().take(3).last().unwrap().0;
    assert_eq!(last, "DELETE /v1.0/drives/D/items/I/permissions/a%21b%2Fc");

    // The link existed before: it stays, and the user gets no address.
    let (online, _sent) = graph(vec![
        online_item("a.mp4", "personal"),
        (200, link("p", "edit")),
    ]);
    let o = options(Scope::Anyone, Role::View);
    let e = create(&online, &o).unwrap_err().to_string();
    assert!(e.contains("Who has access"), "{e}");
}

#[test]
fn existing_access_changes_no_permission() {
    let (online, sent) = graph(vec![online_item("a.mp4", "business")]);
    let answer = create(&online, &options(Scope::Existing, Role::View)).unwrap();
    assert_eq!(answer["link"]["url"], "https://x/item");
    assert_eq!(sent.iter().count(), 1);
}

#[test]
fn each_person_needs_access() {
    let (online, _sent) = graph(vec![
        online_item("a.mp4", "personal"),
        (
            207,
            json!({ "value": [{ "id": "1", "roles": ["read"] },
                { "error": { "message": "No such user" } }] }),
        ),
    ]);
    let mut o = options(Scope::People, Role::View);
    o.people = "a@x.com b@x.com".into();
    let e = create(&online, &o).unwrap_err().to_string();
    assert!(e.contains("No such user"), "{e}");
}

#[test]
fn only_a_real_access_goes() {
    let list = json!({ "value": [
        { "id": "own", "roles": ["owner"], "grantedToV2": { "user": { "displayName": "Ana" } } },
        { "id": "up", "roles": ["read"], "inheritedFrom": {},
          "grantedToV2": { "user": { "displayName": "Leo" } } },
        { "id": "link", "roles": ["write"], "expirationDateTime": "0001-01-01T00:00:00Z",
          "link": { "type": "edit", "scope": "users", "webUrl": "https://x/l" },
          "grantedToIdentitiesV2": [{ "siteUser": { "displayName": "Eva" } }] },
    ]});
    let (online, _sent) = graph(vec![(200, list.clone())]);
    let found = access(&online).unwrap();
    let ids: Vec<_> = found.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, ["link", "own", "up"]);
    assert_eq!(found[0].scope, Some(Scope::People));
    assert_eq!((found[0].role, found[0].expires), (Some(Role::Edit), None));
    assert_eq!(found[0].people, ["Eva"]);
    for id in ["own", "up", "other", ""] {
        let (online, _sent) = graph(vec![(200, list.clone())]);
        assert!(remove(&online, id).is_err(), "{id}");
    }
    let (online, sent) = graph(vec![(200, list.clone()), (204, Value::Null)]);
    remove(&online, "link").unwrap();
    assert!(sent.iter().nth(1).unwrap().0.ends_with("/permissions/link"));
}

#[test]
fn the_address_of_a_person_is_no_link() {
    let scope = |p: Value| permission(&p).scope;
    let link = json!({ "webUrl": "https://1drv.ms/x" });
    let ana = json!({ "user": { "displayName": "Ana" } });
    assert_eq!(scope(json!({ "roles": ["owner"], "link": link })), None);
    let person = json!({ "roles": ["write"], "link": link, "grantedToV2": ana });
    assert_eq!(scope(person), None);
    // Without a person, it is a link, and the largest audience applies.
    let open = json!({ "roles": ["read"], "link": link });
    assert_eq!(scope(open), Some(Scope::Anyone));
}

/// The answer of a personal account (December 2026).
#[test]
fn a_new_password_for_an_old_link_says_what_to_do() {
    let denied = json!({ "error": { "message": "Access is denied." } });
    let old = json!({ "id": "p", "roles": ["read"], "hasPassword": true,
        "link": { "type": "view", "scope": "anonymous", "webUrl": "https://1drv.ms/x" } });
    let mut o = options(Scope::Anyone, Role::View);
    o.password = "secret".into();
    let fails = |list: Value| {
        let answers = vec![
            online_item("a.txt", "personal"),
            (403, denied.clone()),
            (200, json!({ "value": list })),
        ];
        create(&graph(answers).0, &o).unwrap_err().to_string()
    };
    let e = fails(json!([old]));
    assert!(
        e.contains("(Password)") && e.contains("Who has access"),
        "{e}"
    );
    // Without such a link, the reason is a different one.
    assert_eq!(fails(json!([])), "Access is denied.");
}
