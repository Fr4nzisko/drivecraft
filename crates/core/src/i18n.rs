//! The UI text in the language of the user.
//!
//! The code keeps the English text, for example `t("Sync now")`. The catalogs in
//! `i18n/<code>.tsv` give the translation of each English text. They use the
//! format of the Craft apps (`context<TAB>English<TAB>translation`), and the
//! `craft-i18n` crate of the Craft apps does the lookup, the CLDR plurals, the
//! system language, and the language names. A text without a translation
//! shows in English.
//!
//! - [`t`]: a text. [`tc`]: a text in a context. [`tf`]: a text with
//!   `{name}` placeholders.
//! - [`tn`]: a count (`{n}`), with the plural forms of the language. [`tnf`]:
//!   a count with more placeholders.
//! - [`later`]: marks a text that a variable carries to [`t`].
//!
//! The engine makes its messages in the language that is selected when it
//! makes them. A message that is already in the Activity list does not change.
//!
//! To add a language, add `i18n/<code>.tsv` and one line to [`CATALOGS`].
//! The tests check that each catalog translates each text of the code.

use std::cell::Cell;
use std::sync::{LazyLock, PoisonError, RwLock};

use craft_i18n::{Embedded, FileSize, Folder, I18n};

pub use craft_i18n::Lang;

/// The translated languages: (code, shared catalog, catalog). English is
/// the source text, so it has no catalog. DriveCraft has no shared catalog.
static CATALOGS: &Embedded = &[
    ("cs", "", include_str!("../../../i18n/cs.tsv")),
    ("da", "", include_str!("../../../i18n/da.tsv")),
    ("de", "", include_str!("../../../i18n/de.tsv")),
    ("es", "", include_str!("../../../i18n/es.tsv")),
    ("fi", "", include_str!("../../../i18n/fi.tsv")),
    ("fr", "", include_str!("../../../i18n/fr.tsv")),
    ("it", "", include_str!("../../../i18n/it.tsv")),
    ("nb", "", include_str!("../../../i18n/nb.tsv")),
    ("nl", "", include_str!("../../../i18n/nl.tsv")),
    ("pl", "", include_str!("../../../i18n/pl.tsv")),
    // Brazilian Portuguese. craft-i18n gives it to all Portuguese locales.
    ("pt-br", "", include_str!("../../../i18n/pt-br.tsv")),
    ("sv", "", include_str!("../../../i18n/sv.tsv")),
    ("tr", "", include_str!("../../../i18n/tr.tsv")),
    ("uk", "", include_str!("../../../i18n/uk.tsv")),
    ("vi", "", include_str!("../../../i18n/vi.tsv")),
];

static I18N: LazyLock<I18n> = LazyLock::new(|| {
    let offered: Vec<&str> = CATALOGS.iter().map(|(code, _, _)| *code).collect();
    let (i18n, problems) = I18n::new(CATALOGS, &offered);
    for problem in problems {
        eprintln!("Translations: {problem}");
    }
    i18n
});

/// The language that the user selected in Settings. None follows the system.
static SELECTED: RwLock<Option<Lang>> = RwLock::new(None);

thread_local! {
    /// A language for one thread only, for tests that draw in a language.
    static THREAD: Cell<Option<Lang>> = const { Cell::new(None) };
}

/// Selects the language by its code. An empty or unknown code follows the
/// system language.
pub fn set_language(code: &str) {
    let lang = I18N.from_code(code).filter(|_| !code.is_empty());
    *SELECTED.write().unwrap_or_else(PoisonError::into_inner) = lang;
}

/// The code of the selected language, or an empty string for the system
/// language.
pub fn selected() -> String {
    SELECTED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .map(|lang| I18N.code(lang).to_string())
        .unwrap_or_default()
}

/// Uses a language on this thread only, until `None`. For tests.
pub fn set_thread_language(code: Option<&str>) {
    THREAD.set(code.and_then(|c| I18N.from_code(c)));
}

/// The language of the UI now.
pub fn language() -> Lang {
    if let Some(lang) = THREAD.get() {
        return lang;
    }
    let selected = *SELECTED.read().unwrap_or_else(PoisonError::into_inner);
    // The core tests compare English messages on any computer.
    if cfg!(test) {
        return selected.unwrap_or(Lang::EN);
    }
    selected.unwrap_or_else(|| I18N.system_lang())
}

/// The code of the current language, for example "es".
#[cfg(target_os = "macos")]
pub(crate) fn code() -> &'static str {
    I18N.code(language())
}

/// The language of the system, for the Settings page.
pub fn system_language() -> Lang {
    I18N.system_lang()
}

/// The languages by name: (code, the name of the language in itself).
pub fn languages() -> Vec<(String, String)> {
    let mut languages: Vec<_> = I18N
        .languages()
        .into_iter()
        .map(|lang| (I18N.code(lang).to_string(), I18N.name(lang).to_string()))
        .collect();
    let folder = Folder::new("en");
    languages.sort_by_key(|(_, name)| folder.key(name));
    languages
}

/// The name of a language in itself, for example "Italiano".
pub fn name(lang: Lang) -> String {
    I18N.name(lang).to_string()
}

/// The translation of an English text.
pub fn t(english: &str) -> &str {
    I18N.t(language(), english)
}

/// The translation of an English text in a context, for an English word
/// with two meanings: `tc("heading", "Sync")` is the noun of a heading,
/// `t("Sync")` the verb of a button. The catalog row has the context in
/// its first column.
pub fn tc<'a>(context: &str, english: &'a str) -> &'a str {
    I18N.tc(language(), context, english)
}

/// The translation of an English text with `{name}` placeholders, filled.
pub fn tf(english: &str, args: &[(&str, &str)]) -> String {
    craft_i18n::fmt(t(english), args)
}

/// A count in words, with `{n}` filled: `tn(3, "{n} file", "{n} files")`.
/// The two English forms are the key of the `@plural` row of a catalog.
pub fn tn(n: usize, one: &str, other: &str) -> String {
    I18N.trn(language(), n as u64, one, other)
}

/// [`tn`] with more `{name}` placeholders.
pub fn tnf(n: usize, one: &str, other: &str, args: &[(&str, &str)]) -> String {
    craft_i18n::fmt(&tn(n, one, other), args)
}

/// Marks an English text that the code translates later with [`t`], for
/// example a field of a provider. The tests find the text by this call.
pub const fn later(english: &'static str) -> &'static str {
    english
}

/// A number, for example "2,294", in the same format as `{n}` of [`tn`].
pub fn integer(n: u64) -> String {
    I18N.format().integer(n)
}

/// A size in bytes, for example "1.5 GB", in steps of 1024, with the decimal
/// separator of the system region.
pub fn bytes(n: u64) -> String {
    I18N.file_size(language(), n, FileSize::BINARY.byte_symbol())
}

/// A size on the disk of this computer. On macOS in steps of 1000, as Finder
/// and System Settings show it.
pub fn disk_bytes(n: u64) -> String {
    let style = if cfg!(target_os = "macos") {
        FileSize::DECIMAL
    } else {
        FileSize::BINARY
    };
    I18N.file_size(language(), n, style.byte_symbol())
}

#[cfg(test)]
mod tests;
