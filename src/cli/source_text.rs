//! Declarations' source as text: what `symbols --body` and `search symbols
//! --body` print where no JSON format is asked for.
//!
//! In JSON a declaration's source is one line, its line breaks and quotes
//! escaped for every reader to undo. Here each declaration opens with
//! `==> file:line:column name_path (kind) <==`, whose position the next
//! command takes as it stands, and its source follows as the file writes it.
//! What qualifies the answer comes before the declarations, a line for each
//! statement under the name it has in JSON.

use serde_json::{Map, Value};

/// A symbol list as text.
pub fn render(response: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(list) = response.as_object() {
        section(list, &mut lines);
    }
    lines.join("\n")
}

/// Whether `line` is one a declaration opens with here, which no source holds.
pub fn is_heading(line: &str) -> bool {
    let heading = line.strip_prefix("==> ");
    let is_position = |word: &str| {
        let mut parts = word.rsplitn(3, ':');
        let mut is_number = || parts.next().is_some_and(|part| part.parse::<u32>().is_ok());
        is_number() && is_number()
    };
    (heading.and_then(|rest| rest.strip_suffix(" <==")))
        .is_some_and(|rest| rest.split(' ').any(is_position))
}

/// What a list states of itself, then each declaration it holds. A list
/// shown whole states no count, and what read it says nothing of the source.
fn section(list: &Map<String, Value>, lines: &mut Vec<String>) {
    let whole = list.get("count") == list.get("showing") && list.get("count") != Some(&0.into());
    for (key, value) in list {
        match key.as_str() {
            "items" | "backend" => {}
            "count" | "showing" if whole => {}
            _ => state(key, value, lines),
        }
    }
    for declaration in items(list) {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        declared(declaration, lines);
    }
}

fn items(list: &Map<String, Value>) -> impl Iterator<Item = &Map<String, Value>> {
    list.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

/// One declaration: its source, which holds that of whatever it nests, or
/// where the source was left out, what the row states instead and the
/// declarations nested in it.
fn declared(row: &Map<String, Value>, lines: &mut Vec<String>) {
    let text = |key: &str| row.get(key).and_then(Value::as_str);
    let number = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or_default();
    lines.push(format!(
        "==> {}:{}:{} {} ({}) <==",
        text("file").unwrap_or_default(),
        number("line"),
        number("column"),
        text("name_path").or(text("name")).unwrap_or_default(),
        text("kind").unwrap_or_default(),
    ));
    for key in ["degraded_column", "body_omitted"] {
        if let Some(value) = row.get(key) {
            state(key, value, lines);
        }
    }
    if let Some(source) = text("body").or(text("signature")) {
        lines.push(source.to_string());
    }
    if row.contains_key("body") {
        return;
    }
    if let Some(nested) = row.get("children").and_then(Value::as_object) {
        section(nested, lines);
    }
}

fn state(key: &str, value: &Value, lines: &mut Vec<String>) {
    match value {
        Value::Array(statements) => {
            for statement in statements {
                state(key, statement, lines);
            }
        }
        Value::String(statement) => lines.push(format!("{key}: {statement}")),
        value => lines.push(format!("{key}: {value}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_whole_answer_is_its_declarations_as_the_file_writes_them() {
        let response = json!({
            "backend": "ast", "count": 2, "showing": 2,
            "items": [
                {"name": "area", "name_path": "Shape/area", "kind": "method", "file": "a.py",
                 "line": 3, "column": 9, "end_line": 4, "signature": "def area(self)",
                 "body": "    def area(self):\n        return \"\\n\""},
                {"name": "Shape", "name_path": "Shape", "kind": "class", "file": "b.py",
                 "line": 1, "column": 7, "body": "class Shape:\n    n = 1",
                 "children": {"count": 1, "showing": 1, "items": [
                    {"name": "n", "kind": "field", "file": "b.py", "line": 2, "column": 5, "body": "    n = 1"}
                 ]}},
            ],
        });
        assert_eq!(
            render(&response),
            "==> a.py:3:9 Shape/area (method) <==\n    def area(self):\n        return \"\\n\"\n\n\
             ==> b.py:1:7 Shape (class) <==\nclass Shape:\n    n = 1"
        );
        let printed = render(&response);
        let headings: Vec<&str> = printed.lines().filter(|line| is_heading(line)).collect();
        assert_eq!(
            headings,
            [
                "==> a.py:3:9 Shape/area (method) <==",
                "==> b.py:1:7 Shape (class) <=="
            ]
        );
        assert!(!is_heading("==> a.py <=="), "what `head` prints");
    }

    /// What JSON states of an answer that is short, text states too, and
    /// before the source it qualifies.
    #[test]
    fn what_qualifies_an_answer_leads_it() {
        let response = json!({
            "count": 9, "showing": 1, "truncated": true,
            "hints": ["narrow the query", "or raise the ceiling"],
            "coverage_gaps": [{"language": "css", "reason": "server_not_installed"}],
            "items": [
                {"name": "Big", "kind": "class", "file": "a.py", "line": 1, "column": 7,
                 "signature": "class Big", "body_omitted": "response_size",
                 "children": {"count": 2, "showing": 1, "truncated": true, "items": [
                    {"name": "run", "name_path": "Big/run", "kind": "method", "file": "a.py",
                     "line": 2, "column": 9, "body": "    def run(self): ..."}
                 ]}},
            ],
        });
        assert_eq!(
            render(&response),
            "count: 9\nshowing: 1\ntruncated: true\nhints: narrow the query\n\
             hints: or raise the ceiling\n\
             coverage_gaps: {\"language\":\"css\",\"reason\":\"server_not_installed\"}\n\n\
             ==> a.py:1:7 Big (class) <==\nbody_omitted: response_size\nclass Big\n\
             count: 2\nshowing: 1\ntruncated: true\n\n\
             ==> a.py:2:9 Big/run (method) <==\n    def run(self): ..."
        );
        assert_eq!(
            render(&json!({"count": 0, "showing": 0, "items": []})),
            "count: 0\nshowing: 0"
        );
    }
}
