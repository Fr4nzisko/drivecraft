use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::*;

/// The rows that the code needs: (context, English). A plural row has the
/// context `@plural` and the English `one|other`.
fn used_texts() -> BTreeSet<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["crates/core/src", "crates/app/src"] {
        rust_files(&root.join(dir), &mut files);
    }
    let mut out = BTreeSet::new();
    for file in files {
        // This module calls the lookups with variables.
        let path = file.strip_prefix(&root).unwrap();
        if path.components().any(|c| c.as_os_str() == "i18n")
            || file.file_name().is_some_and(|n| n == "i18n.rs")
        {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        out.extend(rows(&text, &file.display().to_string()));
    }
    // The units of `bytes`.
    for unit in ["{n} B", "{n} KB", "{n} MB", "{n} GB", "{n} TB"] {
        out.insert(("unit".into(), unit.into()));
    }
    out.insert(("@id".into(), "language.name".into()));
    out
}

/// The rows that the calls in `code` need. Panics at a call that the
/// catalogs cannot translate; `origin` names the file.
fn rows(code: &str, origin: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for call in calls(code) {
        let (row, wanted) = match (call.name, call.args.as_slice()) {
            ("t" | "tf" | "later", [english]) => {
                ((String::new(), english.clone()), placeholders(english))
            }
            ("tc", [context, english]) => ((context.clone(), english.clone()), BTreeSet::new()),
            ("tn" | "tnf", [one, other]) => {
                let mut wanted = placeholders(one);
                wanted.extend(placeholders(other));
                wanted.remove("n");
                (("@plural".into(), format!("{one}|{other}")), wanted)
            }
            // A variable with a text that `later` marks.
            ("t", []) if !call.deeper => continue,
            _ => panic!("{origin}: {} without its English text", call.name),
        };
        // A call that passes its values in a variable has no list here.
        if matches!(call.name, "tf" | "tnf") && call.values {
            assert_eq!(
                call.names, wanted,
                "{origin}: the values of {} do not match the placeholders of {:?}",
                call.name, row.1
            );
        }
        out.push(row);
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The `{name}` placeholders of an English text.
fn placeholders(english: &str) -> BTreeSet<String> {
    english
        .split('{')
        .skip(1)
        .filter_map(|s| s.split_once('}'))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// A call of `t`, `tc`, `tf`, `tn`, `tnf`, or `later` in Rust code.
#[derive(Debug)]
struct Call {
    name: &'static str,
    /// The string literals of its own arguments.
    args: Vec<String>,
    /// The names of its `("name", value)` pairs.
    names: BTreeSet<String>,
    /// Its values are in a `&[...]` list in the call.
    values: bool,
    /// A string literal deeper inside its arguments.
    deeper: bool,
}

/// Each call in Rust code. A call inside the arguments of a call counts too.
fn calls(code: &str) -> Vec<Call> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let found = ["tnf(", "tn(", "tf(", "tc(", "t(", "later("]
            .into_iter()
            .find(|name| rest.starts_with(name.as_bytes()));
        let before = i.checked_sub(1).map(|j| bytes[j]);
        let word = before.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
        let (Some(name), false) = (found, word) else {
            i += 1;
            continue;
        };
        // Skip a definition: `fn t(`.
        if code[..i].trim_end().ends_with("fn") {
            i += name.len();
            continue;
        }
        let mut j = i + name.len();
        let mut depth = 1;
        let mut call = Call {
            name: name.trim_end_matches('('),
            args: Vec::new(),
            names: BTreeSet::new(),
            values: false,
            deeper: false,
        };
        let mut after_paren = false;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'"' => {
                    let (literal, end) = string_literal(code, j);
                    if depth == 1 {
                        call.args.push(literal);
                    } else {
                        call.deeper = true;
                        if depth == 2 && after_paren {
                            call.names.insert(literal);
                        }
                    }
                    j = end;
                    after_paren = false;
                    continue;
                }
                b if b.is_ascii_whitespace() => {
                    j += 1;
                    continue;
                }
                b'&' if depth == 1 && bytes.get(j + 1) == Some(&b'[') => call.values = true,
                _ => {}
            }
            after_paren = bytes[j] == b'(';
            j += 1;
        }
        out.push(call);
        // Continue inside the arguments: they can hold more calls.
        i += name.len();
    }
    out
}

/// The value of the string literal that starts at `start` (a `"`), and the
/// index after it. Handles `\"`, `\\`, `\n`, and a `\` at the end of a line.
fn string_literal(code: &str, start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut chars = code[start + 1..].char_indices().peekable();
    while let Some((k, c)) = chars.next() {
        match c {
            '"' => return (out, start + 1 + k + 1),
            '\\' => match chars.next().map(|(_, c)| c) {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\r' | '\n') => {
                    while chars.peek().is_some_and(|(_, c)| c.is_whitespace()) {
                        chars.next();
                    }
                }
                Some(c) => out.push(c),
                None => break,
            },
            c => out.push(c),
        }
    }
    panic!("a string literal without its end");
}

/// The rows of a catalog: (context, English).
fn catalog_rows(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let columns: Vec<&str> = l.split('\t').collect();
            assert_eq!(columns.len(), 3, "a row without 3 columns: {l}");
            let unescape = |s: &str| s.replace("\\n", "\n").replace("\\t", "\t");
            (unescape(columns[0]), unescape(columns[1]))
        })
        .collect()
}

#[test]
fn the_scanner_finds_calls() {
    let code = r#"
        let a = t("Sync now");
        let b = tf("Sign in to {name}", &[("name", &x)]);
        let c = tn(n, "{n} file", "{n} files");
        let d = get("not this");
        let e = format!("{}", t("Multi \
                 line"));
        let f = tf("{p} ended", &[("p", x.map_or(t("Nested"), |a| a))]);
        let g = tc("heading", "Sync");
        fn t(english: &str) {}
    "#;
    let found = calls(code);
    let texts: Vec<_> = found.iter().map(|c| c.args.join("|")).collect();
    assert_eq!(
        texts,
        [
            "Sync now",
            "Sign in to {name}",
            "{n} file|{n} files",
            "Multi line",
            "{p} ended",
            "Nested",
            "heading|Sync"
        ]
    );
    // A Windows checkout has CRLF line ends.
    assert_eq!(
        calls("t(\"Multi \\\r\n     line\")")[0].args,
        ["Multi line"]
    );
    // The names of the values, to compare with the placeholders.
    assert_eq!(found[1].names, BTreeSet::from(["name".to_string()]));
    assert_eq!(found[4].names, BTreeSet::from(["p".to_string()]));
    // A text that a `t` call builds with `format!` has no catalog row.
    assert!(calls(r#"t(&format!("Synced {}", n))"#)[0].deeper);
    assert!(!calls("t(hint)")[0].deeper);
}

#[test]
fn the_catalog_test_rejects_calls_it_cannot_translate() {
    let rejected = |code: &'static str| std::panic::catch_unwind(|| rows(code, "test.rs")).is_err();
    assert!(rejected(r#"tf("Sign in to {name}", &[("nme", &x)])"#));
    assert!(rejected(r#"tf("Sign in to {name}", &[])"#));
    assert!(rejected(r#"tf("Sign in to {name}", &[(NAME, &x)])"#));
    assert!(rejected(r#"t(&format!("Synced {}", n))"#));
    assert!(rejected(r#"t("Sync", "now")"#));
    assert!(!rejected(r#"tf("Sign in to {name}", &[("name", &x)])"#));
    assert!(!rejected(r#"tf("Sign in to {name}", &args)"#));
    assert!(!rejected("t(hint)"));
}

#[test]
fn catalogs_have_no_problems() {
    let problems = I18N.check_all();
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn catalogs_translate_each_text() {
    let used = used_texts();
    let mut problems = Vec::new();
    for (code, _, catalog) in CATALOGS {
        let lang = I18N.from_code(code).unwrap();
        let rows: BTreeSet<(String, String)> = catalog_rows(catalog).into_iter().collect();
        for (context, english) in &used {
            // The user decided (December 2026): new texts come only in English
            // and Spanish first. The others show English until then.
            if *code != "es" {
                break;
            }
            if !rows.contains(&(context.clone(), english.clone())) {
                problems.push(format!("{code}: no translation of {context:?} {english:?}"));
            }
        }
        for (context, english) in &rows {
            if !used.contains(&(context.clone(), english.clone())) {
                problems.push(format!(
                    "{code}: the code no longer uses {context:?} {english:?}"
                ));
            }
        }
        if I18N.name(lang) == *code {
            problems.push(format!("{code}: no language.name row"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn every_catalog_file_is_embedded() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../i18n");
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".tsv").map(str::to_string)
        })
        .collect();
    files.sort();
    let embedded: Vec<String> = CATALOGS.iter().map(|(c, _, _)| c.to_string()).collect();
    assert_eq!(files, embedded);
}

#[test]
fn system_locales_select_a_language() {
    let code = |tag: &str| I18N.match_tag(tag).map(|l| I18N.code(l).to_string());
    assert_eq!(code("it-IT").as_deref(), Some("it"));
    assert_eq!(code("pt-PT").as_deref(), Some("pt-br"));
    assert_eq!(code("pt_BR.UTF-8").as_deref(), Some("pt-br"));
    assert_eq!(code("nb-NO").as_deref(), Some("nb"));
    assert_eq!(code("uk-UA").as_deref(), Some("uk"));
    assert_eq!(code("en-GB").as_deref(), Some("en"));
    assert_eq!(code("C").as_deref(), Some("en"));
    assert_eq!(code("ja-JP"), None);
}

#[test]
fn a_thread_language_translates_plurals_and_placeholders() {
    set_thread_language(Some("it"));
    assert_eq!(t("Sync now"), "Sincronizza ora");
    assert_eq!(
        tnf(
            1,
            "{n} new folder in {name}",
            "{n} new folders in {name}",
            &[("name", "Lavoro")]
        ),
        format!("{} nuova cartella in Lavoro", integer(1))
    );
    set_thread_language(Some("uk"));
    assert_ne!(
        tn(5, "{n} file is blocked now.", "{n} files are blocked now."),
        tn(2, "{n} file is blocked now.", "{n} files are blocked now.")
    );
    set_thread_language(None);
    assert_eq!(t("Sync now"), "Sync now");
}

/// Only empty and unknown codes: a known code would change the language of
/// the other tests, which run at the same time.
#[test]
fn an_unknown_language_follows_the_system() {
    set_language("xx");
    assert_eq!(selected(), "");
    set_language("");
    assert_eq!(selected(), "");
}
