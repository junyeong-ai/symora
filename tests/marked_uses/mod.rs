//! Every form a language gives a use, held against what symora answers.
//!
//! A sample under `fixtures/uses` marks its own lines, at their ends:
//!
//! - `!name` declares it. The first such line is where it is asked about.
//! - `=name` uses it by that name: a reference, which a rename edits.
//! - `@name` uses it by another one, as an import alias gives: a reference,
//!   which a rename leaves as it is.
//! - `+name` is renamed with it and no reference to it: a use of what it
//!   overrides or is overridden by, or its entry in `__all__`.
//! - `^name` declares it, and its server refuses to rename it: the answer is an
//!   `unsupported` error.
//! - `~name` is a use the server does not read: no answer counts it, and a hint
//!   names its file.
//! - `?name` is a use nothing tells of, which a text search alone finds.
//! - `>name` declares a function that calls it, by whatever name, and `<name`
//!   what implements or overrides it. Callers and implementations are asked for
//!   where a name has such a line.
//!
//! `Type.member` tells apart declarations that share a name. A form found
//! missing from an answer is added here with its mark, so that it is held for
//! each language that has it and after every change to the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Session;

type Lines = BTreeSet<(String, u32)>;

/// A file of this stem joins the sample while its server runs.
const LATE: &str = "added";

/// The lines that mark one name.
#[derive(Default)]
struct Marked {
    /// Where it is asked about, as `file:line:column`.
    at: String,
    declared: Lines,
    named: Lines,
    by_alias: Lines,
    renamed_with: Lines,
    unread: Lines,
    callers: Lines,
    implementations: Lines,
    is_refused: bool,
}

#[derive(Clone)]
pub struct Sample {
    files: BTreeMap<String, String>,
    comment: &'static str,
    /// Whether its server says when it has read the whole workspace.
    confirms: bool,
}

impl Sample {
    pub fn read(language: &str, comment: &'static str, confirms: bool) -> Self {
        fn add(directory: &Path, root: &Path, files: &mut BTreeMap<String, String>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    add(&path, root, files);
                } else {
                    let name = path.strip_prefix(root).unwrap().display().to_string();
                    files.insert(name, std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/uses")
            .join(language);
        let mut files = BTreeMap::new();
        add(&root, &root, &mut files);
        Self {
            files,
            comment,
            confirms,
        }
    }

    fn without_late(&self) -> Self {
        let mut files = self.files.clone();
        files.retain(|name, _| Path::new(name).file_stem().is_none_or(|stem| stem != LATE));
        Self { files, ..*self }
    }

    /// The sample with each marked file one line further down.
    fn shifted(&self) -> Self {
        let mut shifted = self.clone();
        for content in shifted.files.values_mut() {
            if content.lines().any(|line| !self.marks(line).is_empty()) {
                content.insert_str(0, &format!("{} moves every line\n", self.comment));
            }
        }
        shifted
    }

    fn marks<'a>(&self, line: &'a str) -> Vec<(char, &'a str)> {
        let Some((_, comment)) = line.rsplit_once(self.comment) else {
            return Vec::new();
        };
        comment
            .split_whitespace()
            .map_while(|word| {
                let kind = word
                    .chars()
                    .next()
                    .filter(|kind| "!^=@+~?><".contains(*kind))?;
                Some((kind, &word[1..])).filter(|(_, name)| !name.is_empty())
            })
            .collect()
    }

    fn marked(&self) -> BTreeMap<String, Marked> {
        let mut marked: BTreeMap<String, Marked> = BTreeMap::new();
        for (file, content) in &self.files {
            for (index, line) in content.lines().enumerate() {
                for (kind, name) in self.marks(line) {
                    let at = (file.clone(), index as u32 + 1);
                    let entry = marked.entry(name.to_string()).or_default();
                    match kind {
                        '!' | '^' => {
                            entry.is_refused |= kind == '^';
                            if entry.at.is_empty() {
                                let word = name.rsplit('.').next().unwrap();
                                let column = super::word_column(line, word);
                                entry.at = format!("{file}:{}:{column}", at.1);
                            }
                            entry.declared.insert(at);
                        }
                        '=' => drop(entry.named.insert(at)),
                        '@' => drop(entry.by_alias.insert(at)),
                        '+' => drop(entry.renamed_with.insert(at)),
                        '~' => drop(entry.unread.insert(at)),
                        '>' => drop(entry.callers.insert(at)),
                        '<' => drop(entry.implementations.insert(at)),
                        _ => {}
                    }
                }
            }
        }
        for (name, entry) in &marked {
            assert!(!entry.at.is_empty(), "nothing declares `{name}`");
        }
        marked
    }

    /// How the lines an answer gives differ from the marked ones.
    fn differences(&self, answered: &Lines, marked: &Lines) -> Vec<String> {
        let text = |(file, line): &(String, u32)| {
            let content = self.files.get(file);
            let text = content.and_then(|text| text.lines().nth(*line as usize - 1));
            let text = text.unwrap_or("(no such line)").trim();
            format!("\n    {file}:{line}: {text}")
        };
        let lacking: String = marked.difference(answered).map(text).collect();
        let added: String = answered.difference(marked).map(text).collect();
        [("lacks", lacking), ("adds", added)]
            .into_iter()
            .filter(|(_, lines)| !lines.is_empty())
            .map(|(how, lines)| format!("{how}{lines}"))
            .collect()
    }

    /// Have `root` hold this sample and nothing another of it left there.
    fn write(&self, root: &Path, before: Option<&Self>) {
        for (name, content) in &self.files {
            let same = before.is_some_and(|before| before.files.get(name) == Some(content));
            if !same {
                let path = root.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
        }
        for name in before.iter().flat_map(|before| before.files.keys()) {
            if !self.files.contains_key(name) {
                std::fs::remove_file(root.join(name)).unwrap();
            }
        }
    }
}

/// Hold a running server to the sample: at first, and after a file joins it,
/// every line moves, the file leaves, and all of it goes back.
pub fn assert_every_use_is_answered(session: &Session, sample: &Sample, prepare: impl Fn(&Path)) {
    let root = session.root.as_path();
    let whole = sample;
    let first = whole.without_late();
    first.write(root, None);
    prepare(root);
    let mut wrong = compare(session, "at first", &first, |_| true);

    let added = whole.marked();
    let late = |name: &str| {
        let marked = &added[name];
        let in_late = |(file, _): &(String, u32)| !first.files.contains_key(file);
        marked.named.iter().chain(&marked.by_alias).any(in_late)
    };
    let moved = whole.shifted();
    let moved_first = moved.without_late();
    let mut before = &first;
    for (change, now) in [
        ("a file joins", whole),
        ("every line moves", &moved),
        ("the file leaves", &moved_first),
        ("everything goes back", &first),
    ] {
        now.write(root, Some(before));
        prepare(root);
        wrong.extend(compare(session, change, now, late));
        before = now;
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

fn compare(
    session: &Session,
    change: &str,
    sample: &Sample,
    is_asked: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut wrong = Vec::new();
    for (name, marked) in sample.marked().iter().filter(|(name, _)| is_asked(name)) {
        let refs = session.settled(
            &["refs", &marked.at, "--limit", "99"],
            |page| match sample.confirms {
                true => page.get("indexing").is_none(),
                false => page["indexing"] != "timed_out",
            },
            "the server is ready",
        );
        let answered: Lines = lines_of(&refs)
            .difference(&marked.declared)
            .cloned()
            .collect();
        let uses = marked.named.union(&marked.by_alias).cloned().collect();
        let mut found = vec![("refs", sample.differences(&answered, &uses))];
        found.push(("refs", unread_differences(&refs, &marked.unread)));
        for (command, lines) in [
            ("callers", &marked.callers),
            ("implementations", &marked.implementations),
        ] {
            if !lines.is_empty() {
                let answered = lines_of(&session.ask(&[command, &marked.at, "--limit", "99"]));
                found.push((command, sample.differences(&answered, lines)));
            }
        }

        let word = name.rsplit('.').next().unwrap();
        let other = format!("{word}Renamed");
        let preview = session.ask(&["rename", &marked.at, &other, "--dry-run"]);
        let rename = match marked.is_refused {
            true if preview["error"]["code"] == "unsupported" => Vec::new(),
            true => vec![format!("is not refused: {preview}")],
            false => {
                let edited = [&marked.declared, &marked.named, &marked.renamed_with];
                let edited = edited.into_iter().flatten().cloned().collect();
                sample.differences(&edited_lines(&preview), &edited)
            }
        };
        found.push(("rename", rename));
        for (what, differences) in found {
            let differences = differences.iter();
            wrong.extend(differences.map(|how| format!("{change}: {what} of `{name}` {how}")));
        }
    }
    wrong
}

/// How the files a hint names as holding uses the server does not read differ
/// from the marked ones.
fn unread_differences(page: &Value, marked: &Lines) -> Vec<String> {
    let hints = page["hints"].as_array().into_iter().flatten();
    let mut hints = hints.filter_map(|hint| hint.as_str());
    let hint = hints.find(|hint| hint.contains("finds no use"));
    let files: BTreeSet<&str> = marked.iter().map(|(file, _)| file.as_str()).collect();
    let is_told = match hint {
        Some(hint) => !files.is_empty() && files.iter().all(|file| hint.contains(file)),
        None => files.is_empty(),
    };
    match is_told {
        true => Vec::new(),
        false => vec![format!("does not tell of {files:?} alone: {hint:?}")],
    }
}

fn lines_of(page: &Value) -> Lines {
    let items = page["items"].as_array().unwrap_or_else(|| panic!("{page}"));
    let line = |item: &Value| {
        let file = item["file"].as_str().unwrap().to_string();
        (file, item["line"].as_u64().unwrap() as u32)
    };
    items.iter().map(line).collect()
}

/// The lines a previewed rename edits, as its diffs number them.
fn edited_lines(page: &Value) -> Lines {
    let items = page["items"].as_array().unwrap_or_else(|| panic!("{page}"));
    let mut lines = Lines::new();
    for item in items {
        let file = item["file"].as_str().unwrap();
        for hunk in item["preview"].as_str().unwrap().lines() {
            let Some(old) = hunk.strip_prefix("@@ -") else {
                continue;
            };
            let (line, count) = old.split_once(' ').unwrap().0.split_once(',').unwrap();
            let line: u32 = line.parse().unwrap();
            let count: u32 = count.parse().unwrap();
            lines.extend((line..line + count).map(|line| (file.to_string(), line)));
        }
    }
    lines
}

/// A compilation database for the C and C++ files `root` holds.
pub fn write_compile_commands(root: &Path) {
    let directory = root.canonicalize().unwrap();
    let mut sources: Vec<PathBuf> = std::fs::read_dir(directory.join("src"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    sources.sort();
    let commands: Vec<Value> = (sources.iter())
        .map(|file| {
            let mut arguments = match file.extension().is_some_and(|end| end == "c") {
                true => vec!["cc"],
                false => vec!["c++", "-std=c++20"],
            };
            let file = file.to_str().unwrap();
            arguments.extend(["-Iinc", "-c", file]);
            serde_json::json!({"directory": directory, "file": file, "arguments": arguments})
        })
        .collect();
    let commands = Value::from(commands).to_string();
    std::fs::write(root.join("compile_commands.json"), commands).unwrap();
}
