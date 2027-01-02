//! Every form a language gives a use, held against what symora answers.
//!
//! A sample under `fixtures/uses` marks its own lines, at their ends:
//!
//! - `!name` declares it. The first such line is where it is asked about.
//! - `=name` uses it by that name: a reference, which a rename edits.
//! - `@name` uses it by another one, as an import alias gives: a reference,
//!   which a rename leaves as it is.
//! - `+name` is renamed with it and no reference to it: a use of what it
//!   overrides or is overridden by, or a string that gives its name once more.
//! - `^name` declares it, and its server refuses to rename it: the answer is an
//!   error that says so.
//! - `~name` is a use the server does not read: no answer counts it, and a hint
//!   names its file.
//! - `?name` is a use nothing tells of, which a text search alone finds.
//! - `-name` spells it and is no use of it.
//! - `>name` declares a function that calls it, by whatever name, or begins a
//!   module that does outside any, and `<name`
//!   what implements or overrides it. Callers and implementations are asked for
//!   where a name has such a line.
//!
//! `Type.member` tells apart declarations that share a name. Each line that
//! spells a marked name marks it, and a name is asked about at its uses as well
//! as where it is declared, so that neither rests on what its author thought of.
//! A form found missing from an answer is added here with its mark, so that it is
//! held for each language that has it and after every change to the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Session;

type Lines = BTreeSet<(String, u32)>;

/// A file of this stem, and a directory of this name, joins the sample while its server
/// runs.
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
        let is_late = |part: &std::ffi::OsStr| Path::new(part).file_stem() == Some(LATE.as_ref());
        let mut files = self.files.clone();
        files.retain(|name, _| !Path::new(name).iter().any(is_late));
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
                    .filter(|kind| "!^=@+~?-><".contains(*kind))?;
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
                                entry.at = self.place(&at, name);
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
        let words: BTreeSet<&str> = marked.keys().map(|name| word_of(name)).collect();
        for (file, content) in &self.files {
            for (index, line) in content.lines().enumerate() {
                let marks = self.marks(line);
                let code = match marks.is_empty() {
                    true => line,
                    false => line.rsplit_once(self.comment).unwrap().0,
                };
                for word in code.split(|c: char| !c.is_alphanumeric() && c != '_') {
                    let is_marked = marks.iter().any(|(_, name)| word_of(name) == word);
                    assert!(
                        is_marked || !words.contains(word),
                        "{file}:{} spells `{word}` and does not mark it",
                        index + 1
                    );
                }
            }
        }
        marked
    }

    /// Where a line of `marked` spells `name`, as `file:line:column`.
    fn place(&self, (file, line): &(String, u32), name: &str) -> String {
        let text = self.files[file].lines().nth(*line as usize - 1).unwrap();
        format!("{file}:{line}:{}", super::word_column(text, word_of(name)))
    }

    /// Whether the server names nothing where a line uses `name`: as the keyword of
    /// a Python class pattern, or in a string, as TypeScript may a member.
    fn is_unnamed(&self, (file, line): &(String, u32), name: &str) -> bool {
        let text = self.files[file].lines().nth(*line as usize - 1).unwrap();
        text.trim_start().starts_with("case ") || text.contains(&format!("\"{}\"", word_of(name)))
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

    /// The declarations of a `page` placed where what they are members of is written,
    /// as at the `self` of `self.level = 0`.
    fn misplaced(&self, page: &Value) -> Vec<String> {
        let items = page["items"].as_array().unwrap_or_else(|| panic!("{page}"));
        let is_misplaced = |item: &&Value| {
            let at = |field: &str| item[field].as_u64().unwrap() as usize - 1;
            let text = (self.files[item["file"].as_str().unwrap()].lines()).nth(at("line"));
            let mut named = text.unwrap().chars().skip(at("column"));
            named.find(|c| !c.is_alphanumeric() && *c != '_') == Some('.')
        };
        let misplaced = items.iter().filter(is_misplaced);
        misplaced
            .map(|item| format!("does not place a name: {item}"))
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

/// Hold a running server to the sample: at first, and after files join it,
/// every line moves, the files leave, and all of it goes back.
pub fn assert_every_use_is_answered(session: &Session, sample: &Sample, prepare: impl Fn(&Path)) {
    let root = session.root.as_path();
    let whole = sample;
    let first = whole.without_late();
    first.write(root, None);
    prepare(root);
    let mut wrong = compare(session, "at first", &first, |_| true);
    wrong.extend(compare_at_uses(session, &first));
    wrong.extend(compare_callees(session, &first));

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
        ("files join", whole),
        ("every line moves", &moved),
        ("the files leave", &moved_first),
        ("everything goes back", &first),
    ] {
        now.write(root, Some(before));
        prepare(root);
        wrong.extend(compare(session, change, now, late));
        before = now;
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The part of `Type.member` a line spells.
fn word_of(name: &str) -> &str {
    name.rsplit('.').next().unwrap()
}

/// How the references asked for at each use differ from the marked ones. What a
/// use is of may be declared beside it too, as an object's own member is, and
/// then the answer is that one's. It is of the name there all the same.
fn compare_at_uses(session: &Session, sample: &Sample) -> Vec<String> {
    let mut wrong = Vec::new();
    for (name, marked) in sample.marked() {
        let uses = marked.named.union(&marked.by_alias).cloned().collect();
        for used in &marked.named {
            let at = sample.place(used, &name);
            let refs = session.ask(&["refs", &at, "--limit", "99"]);
            let target = &refs["target"];
            let (file, line) = (target["file"].as_str(), target["line"].as_u64());
            let declared = file
                .zip(line)
                .map(|(file, line)| (file.into(), line as u32));
            if declared.is_some_and(|declared| marked.declared.contains(&declared)) {
                let mut answered = lines_of(&refs);
                answered.retain(|line| !marked.declared.contains(line));
                let differences = sample.differences(&answered, &uses).into_iter();
                wrong.extend(differences.map(|how| format!("refs at {at} of `{name}` {how}")));
            } else if !target["name"].as_str().unwrap().ends_with(word_of(&name))
                && !(target["anchor_status"] == "not_a_symbol" && sample.is_unnamed(used, &name))
            {
                wrong.push(format!("refs at {at} of `{name}` are of {target}"));
            }
        }
    }
    wrong
}

/// Which functions marked to call a name do not list it among what they call, or
/// what it overrides where their line marks that as used.
fn compare_callees(session: &Session, sample: &Sample) -> Vec<String> {
    let mut wrong = Vec::new();
    let all = sample.marked();
    for (name, marked) in &all {
        // A module begins at its first line, and calls nothing as a function.
        for at @ (file, line) in marked.callers.iter().filter(|(_, line)| *line > 1) {
            let asked = session.ask(&["callees", &format!("{file}:{line}"), "--limit", "99"]);
            let named = all.iter().filter(|(other, marked)| {
                word_of(other) == word_of(name) && marked.named.contains(at)
            });
            let declared = named.flat_map(|(_, marked)| &marked.declared);
            let declared: Lines = declared.chain(&marked.declared).cloned().collect();
            if asked["error"].is_object() || lines_of(&asked).is_disjoint(&declared) {
                let text = sample.files[file].lines().nth(*line as usize - 1).unwrap();
                wrong.push(format!("callees of {file}:{line} lack `{name}`: {text}"));
            }
        }
    }
    wrong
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
                let page = session.ask(&[command, &marked.at, "--limit", "99"]);
                found.push((command, sample.differences(&lines_of(&page), lines)));
                found.push((command, sample.misplaced(&page)));
            }
        }

        let other = format!("{}Renamed", word_of(name));
        let preview = session.ask(&["rename", &marked.at, &other, "--dry-run"]);
        let rename = match marked.is_refused {
            true if matches!(
                preview["error"]["code"].as_str(),
                Some("unsupported" | "invalid_argument")
            ) =>
            {
                Vec::new()
            }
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
    let hint = hints.find(|hint| hint.contains("names nothing"));
    let files: BTreeSet<&str> = marked.iter().map(|(file, _)| file.as_str()).collect();
    let is_told = match hint {
        Some(hint) => {
            hint.starts_with(&format!("{} file(s)", files.len()))
                && files.iter().all(|file| hint.contains(file))
        }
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
