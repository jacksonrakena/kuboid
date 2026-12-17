//! Which page a kind gets: user definitions, then the built-ins, then the generic fallback.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;

use super::compile::{CompiledPage, DefError, compile};
use super::def::{OneOrMany, PageDef};
use super::model::Page;
use super::related::{RelatedData, RelatedQuery};
use super::{PageContext, generic, kinds};
use crate::object::KubeObject;
use crate::types::ResourceType;

/// Adds related queries the format cannot express. Runs after the definition's own queries.
pub type QueriesFn = fn(&KubeObject, &PageContext, &mut Vec<RelatedQuery>);
/// Changes the page built from the definition: fills `slot:` sections, adds badges, reorders.
pub type ExtendFn = fn(&KubeObject, &RelatedData, &PageContext, &mut Page);

/// What a group file contributes: an embedded definition and, optionally, Rust hooks.
pub struct Builtin {
    /// Path under `pages/kinds/`, e.g. `workloads/deployment.yaml`.
    pub file: &'static str,
    pub yaml: &'static str,
    pub queries: Option<QueriesFn>,
    pub extend: Option<ExtendFn>,
}

impl Builtin {
    pub const fn yaml(file: &'static str, yaml: &'static str) -> Self {
        Self { file, yaml, queries: None, extend: None }
    }

    pub const fn queries(mut self, f: QueriesFn) -> Self {
        self.queries = Some(f);
        self
    }

    pub const fn extend(mut self, f: ExtendFn) -> Self {
        self.extend = Some(f);
        self
    }
}

/// Most definition files read from the user directory.
const MAX_USER_FILES: usize = 256;
/// The largest user definition file that is read: a page definition is a few kilobytes, and
/// anything bigger was put in the directory by mistake.
pub const MAX_USER_FILE_BYTES: u64 = 1024 * 1024;

/// One page: a compiled definition plus optional Rust hooks (built-ins only).
pub struct PageSpec {
    pub(super) name: Arc<str>,
    pub(super) compiled: CompiledPage,
    pub(super) queries: Option<QueriesFn>,
    pub(super) extend: Option<ExtendFn>,
}

impl PageSpec {
    /// "builtin:workloads/deployment.yaml", "user:mycrd.yaml" or "generic".
    pub fn name(&self) -> &str {
        &self.name
    }

    fn matches(&self, ty: &ResourceType) -> bool {
        self.compiled.matcher.matches(&ty.key.group, &ty.key.version, &ty.kind)
    }
}

pub struct PageRegistry {
    /// The embedded pages: parsed and compiled once per process, shared by every registry.
    embedded: &'static Embedded,
    user: Vec<PageSpec>,
    /// Problems of the embedded pages (normally none), then of the user definitions.
    errors: Vec<DefError>,
}

struct Embedded {
    builtin: Vec<PageSpec>,
    generic: PageSpec,
    errors: Vec<DefError>,
}

fn embedded() -> &'static Embedded {
    static EMBEDDED: OnceLock<Embedded> = OnceLock::new();
    EMBEDDED.get_or_init(|| {
        let (generic, mut errors) = generic_spec();
        let mut builtin = Vec::new();
        for page in kinds::builtins() {
            let loaded = load(&format!("builtin:{}", page.file), page.yaml, false, (page.queries, page.extend));
            builtin.extend(loaded.specs);
            errors.extend(loaded.errors);
        }
        Embedded { builtin, generic, errors }
    })
}

/// Only `match`, read leniently, to say which kinds a broken document was for.
#[derive(Deserialize)]
struct MatchOnly {
    #[serde(rename = "match", default)]
    matcher: Option<LenientMatch>,
}

#[derive(Deserialize)]
struct LenientMatch {
    #[serde(default)]
    group: String,
    #[serde(default)]
    kind: OneOrMany,
}

/// The documents of a YAML text: `(first line, text)`, split at `---` lines. Documents holding
/// nothing but blank lines and comments are skipped.
fn split_documents(text: &str) -> Vec<(usize, String)> {
    let mut documents = Vec::new();
    let mut current = String::new();
    let mut start = 1;
    let mut flush = |current: &mut String, start: usize| {
        let blank = current.lines().all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'));
        if !blank {
            documents.push((start, std::mem::take(current)));
        }
        current.clear();
    };
    for (at, line) in text.lines().enumerate() {
        let marker = line == "---" || line.starts_with("--- ") || line.starts_with("---\t");
        if marker && line.trim_end() == "---" || marker && line[3..].trim_start().starts_with('#') {
            flush(&mut current, start);
            start = at + 2;
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }
    flush(&mut current, start);
    documents
}

/// Parses every document of `text`. A document that does not parse becomes a [`DefError`]
/// with its line and column in the file; the others are returned with their number (from 1).
pub(super) fn parse_documents(source: &str, text: &str) -> (Vec<(usize, PageDef)>, Vec<DefError>) {
    let (mut defs, mut errors) = (Vec::new(), Vec::new());
    for (number, (first_line, document)) in split_documents(text).into_iter().enumerate() {
        match serde_saphyr::from_str::<PageDef>(&document) {
            Ok(def) => defs.push((number + 1, def)),
            Err(error) => {
                let location = error
                    .location()
                    .map(|at| format!("line {} column {}", at.line() as usize + first_line - 1, at.column()));
                let kinds = serde_saphyr::from_str::<MatchOnly>(&document)
                    .ok()
                    .and_then(|m| m.matcher)
                    .map(|m| m.kind.0.into_iter().map(|kind| (m.group.clone(), kind)).collect())
                    .unwrap_or_default();
                errors.push(DefError {
                    source: source.to_owned(),
                    location,
                    message: yaml_message(&error.without_snippet().to_string()),
                    kinds,
                });
            }
        }
    }
    (defs, errors)
}

/// The first line of a YAML error, without the position serde-saphyr appends (it is in
/// `DefError::location`, corrected for the document's place in the file).
fn yaml_message(rendered: &str) -> String {
    let line = rendered.lines().find(|line| !line.trim().is_empty()).unwrap_or_default().trim();
    let cut = [" at line ", " (line ", ", line "].iter().filter_map(|marker| line.rfind(marker)).min();
    let message = cut.map_or(line, |at| &line[..at]).trim_end_matches([':', ',', ' ']);
    if message.is_empty() { "invalid YAML".to_owned() } else { message.to_owned() }
}

struct Loaded {
    specs: Vec<PageSpec>,
    errors: Vec<DefError>,
}

fn load(source: &str, text: &str, user: bool, hooks: (Option<QueriesFn>, Option<ExtendFn>)) -> Loaded {
    let (defs, mut errors) = parse_documents(source, text);
    let several = defs.len() + errors.len() > 1;
    let mut specs = Vec::new();
    for (number, def) in defs {
        match compile(&def, source, user, false) {
            Ok(compiled) => {
                let name = if number > 1 { format!("{source}#{number}") } else { source.to_owned() };
                specs.push(PageSpec { name: name.into(), compiled, queries: hooks.0, extend: hooks.1 });
            }
            Err(found) => errors.extend(found.into_iter().map(|mut error| {
                if several {
                    let location = error.location.take().unwrap_or_default();
                    error.location = Some(format!("document {number} {location}").trim_end().to_owned());
                }
                error
            })),
        }
    }
    Loaded { specs, errors }
}

fn generic_spec() -> (PageSpec, Vec<DefError>) {
    let source = "builtin:generic.yaml";
    let (defs, mut errors) = parse_documents(source, generic::YAML);
    let compiled = defs
        .into_iter()
        .next()
        .map(|(_, def)| compile(&def, source, false, true))
        .and_then(|compiled| compiled.map_err(|found| errors.extend(found)).ok());
    // A broken fallback must still be a page: an empty definition shows Metadata and Conditions.
    let compiled = compiled.unwrap_or_else(|| {
        compile(&PageDef::default(), source, false, true).unwrap_or_else(|_| unreachable!("an empty page compiles"))
    });
    (PageSpec { name: "generic".into(), compiled, queries: None, extend: None }, errors)
}

impl PageRegistry {
    /// The embedded pages only.
    pub fn builtin() -> Self {
        let embedded = embedded();
        PageRegistry { embedded, user: Vec::new(), errors: embedded.errors.clone() }
    }

    /// Built-ins plus `*.yaml` / `*.yml` of `dir` (not recursive, sorted by file name; several
    /// `---` documents per file allowed). Unreadable or invalid documents become `errors()`.
    /// A directory that does not exist is not an error.
    ///
    /// Only regular files (or links to them) of at most [`MAX_USER_FILE_BYTES`] are opened: a
    /// pipe or a device named `x.yaml` would block the read forever, and a huge file is not a
    /// page definition. Both are reported instead. The embedded pages are not recompiled.
    pub fn with_user_dir(dir: &Path) -> Self {
        let mut sources = Vec::new();
        let mut unreadable = Vec::new();
        let mut names: Vec<_> = match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| !name.starts_with('.') && (name.ends_with(".yaml") || name.ends_with(".yml")))
                .collect(),
            Err(_) => Vec::new(),
        };
        names.sort();
        if names.len() > MAX_USER_FILES {
            unreadable.push(DefError {
                source: "user:".to_owned(),
                location: None,
                message: format!(
                    "the pages directory holds {} definition files; only the first {MAX_USER_FILES} (by name) are read",
                    names.len()
                ),
                kinds: Vec::new(),
            });
            names.truncate(MAX_USER_FILES);
        }
        for name in names {
            let path = dir.join(&name);
            let mut skip = |message: String| {
                unreadable.push(DefError {
                    source: format!("user:{name}"),
                    location: None,
                    message,
                    kinds: Vec::new(),
                });
            };
            // `metadata` follows links: what counts is what would be read.
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => continue,
                Ok(meta) if !meta.is_file() => skip("not a regular file: skipped".to_owned()),
                Ok(meta) if meta.len() > MAX_USER_FILE_BYTES => skip(format!(
                    "the file is {} bytes; page definitions of more than {MAX_USER_FILE_BYTES} bytes are not read",
                    meta.len()
                )),
                // Bounded even if the file grows between the check and the read.
                Ok(_) => match read_capped(&path) {
                    Ok(Some(text)) => sources.push((name, text)),
                    Ok(None) => skip(format!("page definitions of more than {MAX_USER_FILE_BYTES} bytes are not read")),
                    Err(error) => skip(format!("cannot read the file: {error}")),
                },
                Err(error) => skip(format!("cannot read the file: {error}")),
            }
        }
        let mut registry = Self::with_user_sources(sources);
        registry.errors.extend(unreadable);
        registry
    }

    /// Built-ins plus user definitions given as `(file name, text)`.
    pub fn with_user_sources(sources: Vec<(String, String)>) -> Self {
        let mut registry = Self::builtin();
        for (name, text) in sources {
            let loaded = load(&format!("user:{name}"), &text, true, (None, None));
            registry.user.extend(loaded.specs);
            registry.errors.extend(loaded.errors);
        }
        registry
    }

    /// User before built-in before generic; a definition naming the version before one that
    /// does not; among equals the first (file name order).
    pub fn page_for(&self, ty: &ResourceType) -> &PageSpec {
        let pick = |specs: &'_ [PageSpec]| -> Option<usize> {
            let versioned = specs.iter().position(|s| s.compiled.matcher.version.is_some() && s.matches(ty));
            versioned.or_else(|| specs.iter().position(|s| s.matches(ty)))
        };
        if let Some(at) = pick(&self.user) {
            return &self.user[at];
        }
        match pick(&self.embedded.builtin) {
            Some(at) => &self.embedded.builtin[at],
            None => &self.embedded.generic,
        }
    }

    /// The fallback page.
    pub fn generic(&self) -> &PageSpec {
        &self.embedded.generic
    }

    /// Every problem found while loading, built-in files first.
    pub fn errors(&self) -> &[DefError] {
        &self.errors
    }

    /// The problems of definitions meant for `ty`.
    pub fn errors_for<'a>(&'a self, ty: &'a ResourceType) -> impl Iterator<Item = &'a DefError> {
        self.errors.iter().filter(move |error| {
            error.kinds.iter().any(|(group, kind)| *group == *ty.key.group && kind.eq_ignore_ascii_case(&ty.kind))
        })
    }

    /// Pages loaded: `(built-in, user)`.
    pub fn counts(&self) -> (usize, usize) {
        (self.embedded.builtin.len(), self.user.len())
    }

    /// Names of the loaded pages, built-ins first (debug HUD, tests).
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.embedded.builtin.iter().chain(&self.user).map(PageSpec::name)
    }
}

/// The text of a file of at most [`MAX_USER_FILE_BYTES`]; `None` for a longer one.
fn read_capped(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut text = String::new();
    let read = std::fs::File::open(path)?.take(MAX_USER_FILE_BYTES + 1).read_to_string(&mut text)?;
    Ok((read as u64 <= MAX_USER_FILE_BYTES).then_some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::testing;

    /// A directory under the system's temporary directory, removed when dropped.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("kuboid-pages-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a temporary directory");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_regular_files_of_a_sane_size_are_read() {
        let dir = TempDir::new("guard");
        let path = |name: &str| dir.0.join(name);
        std::fs::write(path("good.yaml"), WIDGET).expect("write");
        std::fs::write(path("notes.txt"), "not a definition").expect("write");
        std::fs::write(path(".hidden.yaml"), "match: [").expect("write");
        std::fs::create_dir(path("folder.yaml")).expect("mkdir");
        // One byte over the cap: a manifest dump saved here by mistake.
        let big = format!("# {}\n{WIDGET}", "x".repeat(MAX_USER_FILE_BYTES as usize));
        std::fs::write(path("big.yaml"), big).expect("write");
        // A FIFO named like a definition: reading it would block for ever.
        #[cfg(unix)]
        let fifo = std::process::Command::new("mkfifo").arg(path("pipe.yaml")).status().is_ok_and(|s| s.success());
        #[cfg(not(unix))]
        let fifo = false;
        // A link is followed: what counts is what would be read.
        #[cfg(unix)]
        std::os::unix::fs::symlink(path("good.yaml"), path("link.yml")).expect("symlink");

        let registry = PageRegistry::with_user_dir(&dir.0);
        let errors: Vec<String> = registry.errors().iter().map(ToString::to_string).collect();
        let about = |name: &str| errors.iter().filter(|e| e.starts_with(&format!("user:{name}"))).count();
        assert_eq!(about("big.yaml"), 1, "{errors:#?}");
        assert!(errors.iter().any(|e| e.contains("big.yaml") && e.contains("are not read")), "{errors:#?}");
        if fifo {
            assert!(errors.contains(&"user:pipe.yaml: not a regular file: skipped".to_owned()), "{errors:#?}");
        }
        assert_eq!(about("folder.yaml") + about("notes.txt") + about(".hidden.yaml") + about("good.yaml"), 0);
        assert_eq!(errors.len(), 1 + usize::from(fifo), "{errors:#?}");
        let expected = if cfg!(unix) { 2 } else { 1 };
        assert_eq!(registry.counts().1, expected, "good.yaml and the link to it");
        let widget = testing::ty("example.com", "v1", "widgets", "Widget", true);
        assert_eq!(registry.page_for(&widget).name(), "user:good.yaml");

        // A directory that is not there is no definitions and no error.
        let none = PageRegistry::with_user_dir(&path("missing"));
        assert!(none.errors().is_empty() && none.counts().1 == 0);
    }

    #[test]
    fn the_builtin_pages_are_compiled_once() {
        // A change of the user directory recompiles the user files only.
        let (a, b) = (PageRegistry::builtin(), PageRegistry::with_user_sources(Vec::new()));
        assert!(std::ptr::eq(a.embedded, b.embedded));
    }

    const WIDGET: &str = "match: {group: example.com, kind: Widget}\nsections:\n  - title: Spec\n    fields:\n      - {label: Size, value: \"{.spec.size}\"}\n";

    fn user(files: &[(&str, &str)]) -> PageRegistry {
        PageRegistry::with_user_sources(
            files.iter().map(|(name, text)| ((*name).to_owned(), (*text).to_owned())).collect(),
        )
    }

    #[test]
    fn every_builtin_definition_compiles() {
        let registry = PageRegistry::builtin();
        let errors: Vec<String> = registry.errors().iter().map(ToString::to_string).collect();
        assert!(errors.is_empty(), "{errors:#?}");
        let (builtin, user) = registry.counts();
        assert!(builtin >= 2 && user == 0, "the Deployment and OpenSearchCluster pages at least");
        // No two built-ins claim the same kind.
        let mut claims: Vec<(String, String, Option<String>)> = Vec::new();
        for spec in &registry.embedded.builtin {
            let m = &spec.compiled.matcher;
            for kind in &m.kinds {
                let claim = (m.group.to_string(), kind.to_lowercase(), m.version.as_deref().map(str::to_owned));
                assert!(!claims.contains(&claim), "{} claims {claim:?} again", spec.name());
                claims.push(claim);
            }
        }
        assert_eq!(registry.generic().name(), "generic");
    }

    #[test]
    fn user_beats_builtin_beats_generic() {
        let types = testing::types();
        let find = |kind: &str| types.iter().find(|t| &*t.kind == kind).unwrap_or_else(|| panic!("{kind}"));
        let builtin = PageRegistry::builtin();
        assert_eq!(builtin.page_for(find("Deployment")).name(), "builtin:workloads/deployment.yaml");
        assert_eq!(builtin.page_for(find("OpenSearchCluster")).name(), "builtin:opensearch/opensearchcluster.yaml");
        assert_eq!(builtin.page_for(find("Widget")).name(), "generic");

        let deployment = "match: {group: apps, kind: Deployment}\n";
        let registry = user(&[("b.yaml", WIDGET), ("a.yaml", deployment)]);
        assert!(registry.errors().is_empty(), "{:?}", registry.errors());
        assert_eq!(registry.counts().1, 2);
        assert_eq!(registry.page_for(find("Widget")).name(), "user:b.yaml");
        assert_eq!(registry.page_for(find("Deployment")).name(), "user:a.yaml");
        assert_eq!(registry.page_for(find("Pod")).name(), builtin.page_for(find("Pod")).name());
        // Kinds compare ignoring case; the group must match.
        let other = testing::ty("other.io", "v1", "widgets", "Widget", true);
        assert_eq!(registry.page_for(&other).name(), "generic");
    }

    #[test]
    fn a_version_specific_definition_wins() {
        let versionless = "match: {group: example.com, kind: Widget}\n";
        let v2 = "match: {group: example.com, kind: Widget, version: v2}\n";
        let registry = user(&[("a.yaml", versionless), ("b.yaml", v2)]);
        let v1 = testing::ty("example.com", "v1", "widgets", "Widget", true);
        let v2 = testing::ty("example.com", "v2", "widgets", "Widget", true);
        assert_eq!(registry.page_for(&v1).name(), "user:a.yaml");
        assert_eq!(registry.page_for(&v2).name(), "user:b.yaml");
    }

    #[test]
    fn a_broken_user_file_leaves_the_builtin_in_place() {
        let types = testing::types();
        let deployment = types.iter().find(|t| &*t.kind == "Deployment").expect("deployment");
        let broken = "match: {group: apps, kind: Deployment}\nsections:\n  - title: Spec\n    feilds: []\n";
        let registry = user(&[("deploy.yaml", broken)]);
        assert_eq!(registry.page_for(deployment).name(), "builtin:workloads/deployment.yaml");
        let [error] = registry.errors() else { panic!("one error: {:?}", registry.errors()) };
        assert_eq!(error.source, "user:deploy.yaml");
        assert_eq!(error.location.as_deref(), Some("line 4 column 5"));
        assert!(error.message.contains("unknown field `feilds`"), "{}", error.message);
        assert!(!error.message.contains("line"), "the position is in `location`: {}", error.message);
        assert_eq!(error.kinds, [("apps".to_owned(), "Deployment".to_owned())]);
        assert_eq!(registry.errors_for(deployment).count(), 1);
        let pod = types.iter().find(|t| &*t.kind == "Pod").expect("pod");
        assert_eq!(registry.errors_for(pod).count(), 0);

        // A compile error is reported the same way, and does not take the page either.
        let invalid = "match: {group: apps, kind: Deployment}\nsections:\n  - {related: pods}\n";
        let registry = user(&[("deploy.yaml", invalid)]);
        assert_eq!(registry.page_for(deployment).name(), "builtin:workloads/deployment.yaml");
        assert_eq!(registry.errors()[0].location.as_deref(), Some("sections[0].related"));
        assert_eq!(registry.errors_for(deployment).count(), 1);

        // Not YAML at all: no kinds, still an error and not a crash.
        let registry = user(&[("junk.yaml", "match: [unclosed\n  - nope: {")]);
        assert_eq!((registry.errors().len(), registry.counts().1), (1, 0));
        assert!(registry.errors()[0].kinds.is_empty());
    }

    #[test]
    fn several_documents_in_one_file() {
        let text = format!(
            "# two pages and a broken one\n{WIDGET}---\nmatch: {{group: example.com, kind: Gadget}}\nsections:\n  - {{title: X, colums: 1}}\n--- # third\nmatch: {{group: example.com, kind: Gizmo}}\n---\n\n# nothing here\n"
        );
        let registry = user(&[("many.yaml", &text)]);
        assert_eq!(registry.counts().1, 2);
        let names: Vec<&str> = registry.names().filter(|name| name.starts_with("user:")).collect();
        assert_eq!(names, ["user:many.yaml", "user:many.yaml#3"]);
        let [error] = registry.errors() else { panic!("one error: {:?}", registry.errors()) };
        // Line 10 of the file: the fourth line of the second document.
        assert_eq!(error.location.as_deref().map(|l| l.split(" column").next().unwrap_or_default()), Some("line 10"));
        assert_eq!(error.kinds, [("example.com".to_owned(), "Gadget".to_owned())]);
        let gizmo = testing::ty("example.com", "v1", "gizmos", "Gizmo", true);
        assert_eq!(registry.page_for(&gizmo).name(), "user:many.yaml#3");

        // Compile errors of a multi-document file say which document.
        let text = format!("{WIDGET}---\nmatch: {{group: example.com}}\n");
        let registry = user(&[("two.yaml", &text)]);
        assert_eq!(registry.errors()[0].location.as_deref(), Some("document 2 match.kind"));
    }

    #[test]
    fn the_user_directory_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).expect("write");
        write("b-widget.yaml", WIDGET);
        write("a-gadget.yml", "match: {group: example.com, kind: Gadget}\n");
        write("notes.txt", "not a page");
        write(".hidden.yaml", "match: {group: example.com, kind: Hidden}\n");
        write("broken.yaml", "match: {group: example.com, kind: Broken}\nnope: 1\n");
        std::fs::create_dir(dir.path().join("nested.yaml")).expect("mkdir");
        let registry = PageRegistry::with_user_dir(dir.path());
        let names: Vec<&str> = registry.names().filter(|name| name.starts_with("user:")).collect();
        assert_eq!(names, ["user:a-gadget.yml", "user:b-widget.yaml"]);
        let [error] = registry.errors() else { panic!("one error: {:?}", registry.errors()) };
        assert_eq!((error.source.as_str(), error.kinds[0].1.as_str()), ("user:broken.yaml", "Broken"));
        assert_eq!(error.to_string().split(": ").next(), Some("user:broken.yaml line 2 column 1"));

        // No directory: just the built-ins.
        let none = PageRegistry::with_user_dir(&dir.path().join("missing"));
        assert_eq!((none.counts().1, none.errors().len()), (0, 0));
    }
}
