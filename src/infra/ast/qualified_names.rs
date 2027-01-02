//! The places where code reaches a name through something else: in Python after a dot,
//! as a keyword, or in a string that is the name, and in TypeScript and JavaScript after
//! a dot, as a key of a pattern or in such a string.

use std::collections::BTreeSet;

use tree_sitter::{Node, Tree};

use super::call_sites::{python_callee, scalar_start};
use super::supertypes::{WrittenName, parse};
use super::{DeclaredAs, LineStarts, attribute_at, is_identifier_char};
use crate::models::symbol::Language;

/// The functions that copy an object with the attributes their keywords name
/// changed: of `dataclasses` and `copy`, and of `attrs`.
pub const COPIES_WITH_CHANGES: [&str; 2] = ["replace", "evolve"];

/// The functions given an object and the name of one of its attributes: the
/// builtins, `setattr` of `pytest`'s `monkeypatch` and `object` of `mock.patch`.
const TAKES_AN_ATTRIBUTE: [&str; 5] = ["getattr", "hasattr", "setattr", "delattr", "object"];

/// The functions of `operator` given the names of attributes of an object that comes
/// later.
const NAMES_AN_ATTRIBUTE: [&str; 2] = ["attrgetter", "methodcaller"];

/// The methods of a mapping given a key of it first.
const TAKES_A_KEY: [&str; 3] = ["get", "pop", "setdefault"];

/// What gives the attributes of an object by their names: the builtin and attribute of
/// any, `asdict` of `dataclasses` and `attrs`, the methods of a named tuple and of
/// `pydantic`'s models, and the attribute of an enumeration.
const GIVES_ATTRIBUTES: [&str; 6] = [
    "vars",
    "__dict__",
    "asdict",
    "_asdict",
    "model_dump",
    "__members__",
];

/// The functions that hand their keywords to the function they are given first: of
/// `functools`, `concurrent.futures` and `asyncio`.
const HANDS_KEYWORDS_ON: [&str; 4] = ["partial", "partialmethod", "submit", "to_thread"];

/// The keywords by which a call is given those of a function it is to call, as a
/// `Thread` and a `multiprocessing` pool are.
const GIVES_KEYWORDS: [&str; 2] = ["kwargs", "kwds"];

/// What holds a declaration, and so what it is reached through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    Module,
    Class(WrittenName),
    /// An object of TypeScript or JavaScript, whatever declares it.
    Object,
    /// The function whose parameter it is, which a call names as a keyword.
    Callable(WrittenName),
    /// A function whose local variable it is, which nothing reaches from elsewhere.
    Body,
}

/// What holds the name declared at a position. In Python an attribute assigned through
/// `self` is its class's; in TypeScript and JavaScript only what an object holds has one.
pub fn holder_of(content: &str, language: Language, (line, column): (u32, u32)) -> Option<Holder> {
    let tree = parse(content, language)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let root = tree.root_node();
    let name = root.named_descendant_for_byte_range(at, at + 1)?;
    match language {
        Language::Python => {}
        Language::TypeScript | Language::JavaScript => {
            return is_member(name).then_some(Holder::Object);
        }
        _ => return None,
    }
    let is_attribute = (name.parent()).is_some_and(|parent| parent.kind() == "attribute");
    for node in std::iter::successors(name.parent(), Node::parent) {
        let holds = |part| {
            (node.child_by_field_name(part))
                .is_some_and(|part: Node| part.byte_range().contains(&name.start_byte()))
        };
        match node.kind() {
            _ if holds("name") => {}
            "class_definition" => {
                let class = node.child_by_field_name("name")?;
                return Some(Holder::Class(WrittenName::of(content, class)));
            }
            "function_definition" if holds("parameters") => {
                let function = node.child_by_field_name("name")?;
                return Some(Holder::Callable(WrittenName::of(content, function)));
            }
            "function_definition" if !is_attribute => return Some(Holder::Body),
            _ => {}
        }
    }
    Some(Holder::Module)
}

/// The name of what a call gives the parameter or field declared at a position to, as a
/// keyword: of the function, or of the class that is made by it.
pub fn called_with(content: &str, at: (u32, u32)) -> Option<String> {
    match holder_of(content, Language::Python, at)? {
        Holder::Class(class) => (attribute_at(content, at))
            .filter(|attribute| attribute.declared_as == DeclaredAs::Field)
            .map(|_| class.name),
        Holder::Callable(function) => match function.name.as_str() {
            "__init__" | "__new__" => (attribute_at(content, (function.line, function.column)))
                .map(|constructor| constructor.class.name),
            _ => Some(function.name),
        },
        _ => None,
    }
}

/// The parameter `name` of the function whose name stands at a position.
pub fn parameter_of(content: &str, (line, column): (u32, u32), name: &str) -> Option<WrittenName> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let function = (tree.root_node())
        .named_descendant_for_byte_range(at, at + 1)?
        .parent()
        .filter(|function| function.kind() == "function_definition")?;
    parameters(function)
        .into_iter()
        .find(|parameter| &content[parameter.byte_range()] == name)
        .map(|parameter| WrittenName::of(content, parameter))
}

/// Whether the function whose name stands at a position takes any keyword, as one with
/// a `**rest` does; `None` where no function is declared.
pub fn takes_any_keyword(content: &str, (line, column): (u32, u32)) -> Option<bool> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let function = (tree.root_node())
        .named_descendant_for_byte_range(at, at + 1)?
        .parent()
        .filter(|function| function.kind() == "function_definition")?;
    let parameters = function.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let mut named = parameters.named_children(&mut cursor);
    Some(named.any(|parameter| {
        let name = match parameter.kind() {
            "typed_parameter" => parameter.named_child(0),
            _ => Some(parameter),
        };
        name.is_some_and(|name| name.kind() == "dictionary_splat_pattern")
    }))
}

/// Where the other declarations of an `@overload`ed function name the parameter declared
/// at a position. They are one function, whose every declaration a call may run by.
pub fn parameter_in_overloads(content: &str, (line, column): (u32, u32)) -> Vec<(u32, u32)> {
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let text = |node: Node| &content[node.byte_range()];
    let found = || {
        let at = LineStarts::new(content).byte(line, column)?;
        let asked = (tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
        let function = enclosing(asked, "function_definition")?;
        let name = function.child_by_field_name("name").map(text)?;
        let is_statement = |node: &Node| {
            node.parent()
                .is_some_and(|above| above.kind() != "decorated_definition")
        };
        let block = std::iter::successors(Some(function), Node::parent)
            .find(is_statement)?
            .parent()?;
        let mut cursor = block.walk();
        let declared = block.named_children(&mut cursor).filter_map(|statement| {
            let function = match statement.kind() {
                "decorated_definition" => statement.child_by_field_name("definition")?,
                _ => statement,
            };
            let is_named = (function.child_by_field_name("name")).is_some_and(|n| text(n) == name);
            (function.kind() == "function_definition" && is_named).then(|| {
                let mut cursor = statement.walk();
                let mut decorators = statement.named_children(&mut cursor);
                let is_overload = decorators.any(|node| {
                    let named = node.named_child(0).filter(|_| node.kind() == "decorator");
                    named.and_then(python_callee).map(text) == Some("overload")
                });
                (function, is_overload)
            })
        });
        let declared: Vec<(Node, bool)> = declared.collect();
        let is_one = parameters(function).contains(&asked)
            && declared
                .iter()
                .rev()
                .skip(1)
                .all(|(_, is_overload)| *is_overload);
        let others = (declared.iter())
            .flat_map(|(function, _)| parameters(*function))
            .filter(|parameter| is_one && *parameter != asked && text(*parameter) == text(asked));
        Some(
            others
                .map(|parameter| scalar_start(content, parameter))
                .collect(),
        )
    };
    found().unwrap_or_default()
}

/// The names of the parameters of a function or a lambda.
fn parameters(function: Node) -> Vec<Node> {
    let Some(parameters) = function.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = parameters.walk();
    let named = parameters.named_children(&mut cursor);
    named
        .filter_map(|parameter| match parameter.kind() {
            "identifier" => Some(parameter),
            // `a: int`, `*a` and `*a: int` hold the name first, and `a=1` names it.
            _ => std::iter::successors(Some(parameter), |node| {
                node.child_by_field_name("name")
                    .or_else(|| node.named_child(0))
            })
            .take(3)
            .find(|node| node.kind() == "identifier"),
        })
        .collect()
}

/// What a name is reached through, by a place where a server says what that is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Through {
    /// A value, at whose type's declaration its attributes are.
    Value((u32, u32)),
    /// A class, or an instance of it: one that `C()` makes or `self` is. Of a call
    /// it is what is called, which may be no class.
    Class((u32, u32)),
    /// What is above a class, as `super()` is.
    Above((u32, u32)),
    /// An expression no name stands for.
    Unnamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// `order.total`, or `getattr(order, "total")`
    Attribute,
    /// `Order(total=3)`, `Order(**{"total": 3})` or `partial(Order, total=3)`
    Keyword,
    /// `replace(order, total=3)`
    Change,
    /// `case Order(total=t)`
    Pattern,
    /// `row["total"]`, or `row.get("total")`
    Key,
    /// A string that is the name, of which the code around it does not say what it is for.
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedName {
    /// Its 1-indexed line and Unicode-scalar column.
    pub at: (u32, u32),
    pub form: Form,
    pub through: Through,
    /// The last name of what it is reached through.
    pub by: Option<String>,
    /// Of a keyword, the last names of what its call is given and is a method of: one
    /// that is called in turn may be what takes it.
    pub beside: Vec<String>,
    /// The name of what is called, where it is that of a function that hands the keyword
    /// to the one it is given: another of that name takes it itself.
    pub handed_on_by: Option<(u32, u32)>,
}

/// How the name at a position is reached through something else; `None` where it
/// is written alone.
pub fn qualified_at(content: &str, (line, column): (u32, u32)) -> Option<QualifiedName> {
    let tree = parse(content, Language::Python)?;
    let at = LineStarts::new(content).byte(line, column)?;
    let name = (tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
    qualified(content, name)
}

/// Every place where `content` reaches `name` through something else, in order.
pub fn qualified_names(content: &str, language: Language, name: &str) -> Vec<QualifiedName> {
    if !may_qualify(content, language, name) {
        return Vec::new();
    }
    let Some(tree) = parse(content, language) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if &content[node.byte_range()] == name {
            found.extend(match language {
                Language::Python => qualified(content, node),
                _ => member_taken(content, node),
            });
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    found.sort_by_key(|found| found.at);
    found
}

/// The calls of `content` that give one of `called` ([`names_called_by`]) keywords by a
/// `**value` which does not show them, and the copies that are so changed: each as the
/// keyword it may give, at the place of that.
pub fn keywords_given_by_value(content: &str, called: &BTreeSet<String>) -> Vec<QualifiedName> {
    if !content.contains("**") {
        return Vec::new();
    }
    let Some(tree) = parse(content, Language::Python) else {
        return Vec::new();
    };
    let called = names_called_by(content, called);
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if let Some(value) = given_by_value(node) {
            let (form, through, by) = keyword_of(content, node);
            let by = by.map(|by| class_called(content, by).unwrap_or(by));
            let by = by.map(|by| content[by.byte_range()].to_string());
            if form == Form::Change || by.as_ref().is_some_and(|by| called.contains(by)) {
                found.push(QualifiedName {
                    at: scalar_start(content, value),
                    form,
                    through,
                    by,
                    beside: Vec::new(),
                    handed_on_by: None,
                });
            }
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    found
}

/// The names by which `content` may call one of `called`: those, and what stands for one
/// there ([`stand_ins_for`]), a local variable included.
pub fn names_called_by(content: &str, called: &BTreeSet<String>) -> BTreeSet<String> {
    let mut names = called.clone();
    if let Some(tree) = parse(content, Language::Python) {
        let found = stand_ins(content, &tree, called);
        names.extend(found.into_iter().map(|found| found.name));
    }
    names
}

/// What a module has stand for a function or class of another.
pub struct StandIn {
    pub name: String,
    /// Whether it is a class derived from that one, and made as it is.
    pub is_derived: bool,
    is_global: bool,
}

/// What other files may call one of the functions and classes `names` by through
/// `content`: what one is assigned, handed to or imported as there, a class derived from
/// it, and a function that gives it its own keywords, as `make` in
/// `def make(**given): return Order(**given)`.
pub fn stand_ins_for(content: &str, names: &BTreeSet<String>) -> Vec<StandIn> {
    let words = content.split(|c| !is_identifier_char(c));
    let may_stand = words.filter(|word| names.contains(*word)).any(|word| {
        let at = word.as_ptr() as usize - content.as_ptr() as usize;
        let line = &content[content[..at].rfind('\n').map_or(0, |end| end + 1)..at];
        let after = &content[at + word.len()..];
        line.contains('=') && !after.starts_with('(')
            || line.trim_start().starts_with("class ")
            || after.starts_with(" as ")
    });
    if !may_stand && !content.contains("**") {
        return Vec::new();
    }
    let tree = parse(content, Language::Python);
    let found = tree.iter().flat_map(|tree| stand_ins(content, tree, names));
    found.filter(|found| found.is_global).collect()
}

fn stand_ins(content: &str, tree: &Tree, names: &BTreeSet<String>) -> Vec<StandIn> {
    let text = |node: Node| &content[node.byte_range()];
    let is_called = |node: Node| {
        let call = std::iter::successors(node.parent(), Node::parent)
            .find(|above| above.kind() != "attribute");
        call.is_some_and(|call| {
            let function = call.child_by_field_name("function");
            call.kind() == "call" && function.and_then(python_callee) == Some(node)
        })
    };
    let mut found = Vec::new();
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
        if node.kind() != "identifier" || !names.contains(text(node)) {
            continue;
        }
        let handing = || {
            let call = enclosing(node, "call").filter(|call| given_by_value(*call).is_some())?;
            let function = enclosing(call, "function_definition")?;
            let name = function.child_by_field_name("name")?;
            match text(name) {
                "__init__" | "__new__" => {
                    enclosing(function, "class_definition")?.child_by_field_name("name")
                }
                _ => Some(name),
            }
        };
        let assigned = || {
            let assignment = enclosing(node, "assignment")?;
            let right = assignment.child_by_field_name("right")?;
            assignment
                .child_by_field_name("left")
                .filter(|left| left.kind() == "identifier")
                .filter(|_| right.byte_range().contains(&node.start_byte()))
        };
        let derived = || {
            let bases = std::iter::successors(node.parent(), Node::parent)
                .find(|above| !matches!(above.kind(), "attribute" | "subscript"))?;
            let class = bases.parent()?;
            (class.child_by_field_name("superclasses") == Some(bases))
                .then(|| class.child_by_field_name("name"))?
        };
        let alias = || {
            let import = node.parent()?.parent()?;
            (import.kind() == "aliased_import").then(|| import.child_by_field_name("alias"))?
        };
        let (stand_in, is_handing, is_derived) = match is_called(node) {
            true => (handing(), true, false),
            false => match derived() {
                Some(class) => (Some(class), false, true),
                None => (alias().or_else(assigned), false, false),
            },
        };
        found.extend(stand_in.map(|name| StandIn {
            name: text(name).to_string(),
            is_derived,
            is_global: is_handing || enclosing(name, "function_definition").is_none(),
        }));
    }
    found
}

/// The class that `called`, the first parameter of a class method, stands for.
fn class_called<'t>(content: &str, called: Node<'t>) -> Option<Node<'t>> {
    let class = class_of_self(content, called)?;
    let method = enclosing(called, "function_definition")?.parent()?;
    let mut cursor = method.walk();
    let mut decorators = method.named_children(&mut cursor);
    (decorators.any(|node| &content[node.byte_range()] == "@classmethod")).then_some(class)
}

/// Every name that `content` takes after a dot of one of `imported`, or of what it takes of
/// that, told without parsing it.
pub fn taken_of(content: &str, imported: &BTreeSet<String>) -> BTreeSet<String> {
    let mut taken = BTreeSet::new();
    let mut last = 0..0;
    for (dot, _) in content.match_indices('.') {
        let before = content[..dot].trim_end_matches(is_identifier_char).len();
        let goes_on = before < dot && last == (before..dot);
        if goes_on || imported.contains(&content[before..dot]) {
            let after = &content[dot + 1..];
            let length = after
                .find(|c| !is_identifier_char(c))
                .unwrap_or(after.len());
            last = dot + 1..dot + 1 + length;
            taken.insert(content[last.clone()].to_string());
        }
    }
    taken
}

/// `name` where TypeScript or JavaScript takes it of an object, or writes it as a string.
/// What that is of is not told where the server names nothing at it: it has no type.
fn member_taken(content: &str, name: Node) -> Option<QualifiedName> {
    let parent = name.parent()?;
    let form = match name.kind() {
        "shorthand_property_identifier_pattern" => Form::Attribute,
        "property_identifier" if matches!(parent.kind(), "member_expression" | "pair_pattern") => {
            Form::Attribute
        }
        "string_fragment" => {
            // `"price" as const` is the string that it is without its type.
            let is_typed = |node: &Node| {
                (node.parent()).is_some_and(|above| {
                    matches!(above.kind(), "as_expression" | "satisfies_expression")
                })
            };
            let string =
                std::iter::successors(Some(parent), Node::parent).find(|node| !is_typed(node))?;
            let user = string.parent()?;
            let is_key = match user.kind() {
                "subscript_expression" => user.child_by_field_name("index") == Some(string),
                "binary_expression" => user.child(1).is_some_and(|sign| sign.kind() == "in"),
                "arguments" => is_given_with_an_object(user, string),
                "array" => user.parent().is_some_and(|given| {
                    given.kind() == "arguments" && is_given_with_an_object(given, user)
                }),
                _ => false,
            };
            if is_key { Form::Attribute } else { Form::Text }
        }
        _ => return None,
    };
    Some(QualifiedName {
        at: scalar_start(content, name),
        form,
        through: Through::Unnamed,
        by: None,
        beside: Vec::new(),
        handed_on_by: None,
    })
}

/// Whether a call of JavaScript is given `name` after an object, which it may take the
/// member so named of, as `sortBy(orders, "price")` and `Reflect.get(order, "price")` do.
fn is_given_with_an_object(arguments: Node, name: Node) -> bool {
    let first = arguments.named_child(0).filter(|first| *first != name);
    first.is_some_and(|first| {
        matches!(
            first.kind(),
            "identifier"
                | "this"
                | "member_expression"
                | "subscript_expression"
                | "call_expression"
                | "new_expression"
                | "await_expression"
                | "parenthesized_expression"
                | "non_null_expression"
                | "as_expression"
        )
    })
}

/// Whether `name` is declared as a member of an object, as a parameter that a
/// constructor makes one is.
fn is_member(name: Node) -> bool {
    let makes_a_member = |parameter: Node| {
        let mut cursor = parameter.walk();
        let mut children = parameter.children(&mut cursor);
        matches!(
            parameter.kind(),
            "required_parameter" | "optional_parameter"
        ) && children.any(|child| matches!(child.kind(), "accessibility_modifier" | "readonly"))
    };
    name.kind() == "property_identifier" || name.parent().is_some_and(makes_a_member)
}

fn qualified<'t>(content: &str, name: Node<'t>) -> Option<QualifiedName> {
    if !matches!(name.kind(), "identifier" | "string_content") {
        return None;
    }
    let parent = name.parent()?;
    let is_field = |field| parent.child_by_field_name(field) == Some(name);
    let called_in = |node: Node<'t>| {
        std::iter::successors(node.parent(), Node::parent).find(|node| node.kind() == "call")
    };
    let mut call = None;
    let (form, through, by) = match parent.kind() {
        "attribute" if is_field("attribute") => {
            let object = parent.child_by_field_name("object")?;
            (Form::Attribute, through(content, object), last_name(object))
        }
        "string" => {
            let text = (Form::Text, Through::Unnamed, None);
            match parent.parent()?.kind() {
                "pair" => {
                    let given = called_in(parent)
                        .and_then(|given| Some((given, keyword_in(content, parent, given)?)));
                    given.map_or(text, |(given, keyword)| {
                        call = Some(given);
                        keyword
                    })
                }
                "subscript" => {
                    let mapping = parent.parent()?.child_by_field_name("value")?;
                    match mapping == parent {
                        true => return None,
                        false => key_of(content, mapping),
                    }
                }
                "argument_list" => named_to_call(content, parent).unwrap_or(text),
                _ => text,
            }
        }
        // A pattern writes `a.b` as an import does.
        "dotted_name" if parent.parent()?.kind().ends_with("_pattern") => {
            let object = name.prev_named_sibling()?;
            (Form::Attribute, through(content, object), Some(object))
        }
        "keyword_argument" if is_field("name") => {
            keyword_of(content, *call.insert(called_in(parent)?))
        }
        "keyword_pattern" if parent.named_child(0) == Some(name) => {
            let pattern = std::iter::successors(parent.parent(), Node::parent)
                .find(|node| node.kind() == "class_pattern")?;
            let class = pattern.named_child(0).and_then(last_child);
            (Form::Pattern, name_at(content, class), class)
        }
        _ => return None,
    };
    let text = |node: Node| content[node.byte_range()].to_string();
    Some(QualifiedName {
        at: scalar_start(content, name),
        form,
        through,
        by: by.map(text),
        beside: call.into_iter().flat_map(beside).map(text).collect(),
        handed_on_by: call
            .and_then(|call| hands_keywords_on(content, call))
            .map(|callee| scalar_start(content, callee)),
    })
}

/// What `string`, an argument of a call, names of another: an attribute of an object or a
/// key of a mapping.
fn named_to_call<'t>(content: &str, string: Node<'t>) -> Option<(Form, Through, Option<Node<'t>>)> {
    let function = string.parent()?.parent()?.child_by_field_name("function")?;
    let called = &content[python_callee(function)?.byte_range()];
    if NAMES_AN_ATTRIBUTE.contains(&called) {
        return Some((Form::Attribute, Through::Unnamed, None));
    }
    match string.prev_named_sibling() {
        None if TAKES_A_KEY.contains(&called) => {
            Some(key_of(content, function.child_by_field_name("object")?))
        }
        Some(object)
            if object.prev_named_sibling().is_none() && TAKES_AN_ATTRIBUTE.contains(&called) =>
        {
            Some((Form::Attribute, through(content, object), last_name(object)))
        }
        _ => None,
    }
}

/// What a key of `mapping` is of: where that gives the attributes of an object, of the
/// object.
fn key_of<'t>(content: &str, mapping: Node<'t>) -> (Form, Through, Option<Node<'t>>) {
    let object = last_name(mapping)
        .filter(|name| GIVES_ATTRIBUTES.contains(&&content[name.byte_range()]))
        .and_then(|_| {
            let (function, given) = match mapping.kind() {
                "call" => (
                    mapping.child_by_field_name("function")?,
                    given_first(mapping),
                ),
                _ => (mapping, None),
            };
            given.or_else(|| function.child_by_field_name("object"))
        });
    let (form, of) = object.map_or((Form::Key, mapping), |object| (Form::Attribute, object));
    (form, through(content, of), last_name(of))
}

/// The first `**value` among the arguments of a call that is no dictionary written there.
fn given_by_value(node: Node) -> Option<Node> {
    let call = Some(node).filter(|node| node.kind() == "call")?;
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let mut given = arguments.named_children(&mut cursor);
    given.find(|given| {
        let value = given.named_child(0);
        given.kind() == "dictionary_splat" && value.is_some_and(|v| !is_written_out(v))
    })
}

/// Whether `value` is a dictionary that shows each of its keys.
fn is_written_out(value: Node) -> bool {
    let mut cursor = value.walk();
    value.kind() == "dictionary"
        && value
            .named_children(&mut cursor)
            .all(|item| item.kind() == "pair")
}

/// What a keyword of `call` is of: of what the call copies, of the function it hands it
/// to, or of what is called.
fn keyword_of<'t>(content: &str, call: Node<'t>) -> (Form, Through, Option<Node<'t>>) {
    if let Some(object) = copied_by(content, call) {
        return (Form::Change, through(content, object), last_name(object));
    }
    let given = given_first(call).filter(|given| {
        hands_keywords_on(content, call).is_some() && python_callee(*given).is_some()
    });
    let called = given.or(call.child_by_field_name("function"));
    (
        Form::Keyword,
        called_at(content, called),
        called.and_then(python_callee),
    )
}

/// What `call` calls, where its name is that of a function that hands its keywords on.
fn hands_keywords_on<'t>(content: &str, call: Node<'t>) -> Option<Node<'t>> {
    let callee = call.child_by_field_name("function").and_then(python_callee);
    callee.filter(|callee| HANDS_KEYWORDS_ON.contains(&&content[callee.byte_range()]))
}

/// What the keyword is of that `string` names as a key of a dictionary which `call`
/// takes its keywords from, or those of the function it is given; `None` where the
/// dictionary is a value as any other.
fn keyword_in<'t>(
    content: &str,
    string: Node,
    call: Node<'t>,
) -> Option<(Form, Through, Option<Node<'t>>)> {
    let pair = string.parent()?;
    let dictionary = pair.parent().filter(|node| node.kind() == "dictionary")?;
    let given = dictionary.parent()?;
    let is_of_call = given.parent().and_then(|arguments| arguments.parent()) == Some(call);
    if !is_of_call || pair.child_by_field_name("key") != Some(string) {
        return None;
    }
    let name_of = |argument: Node| {
        let name = argument.child_by_field_name("name")?;
        Some(&content[name.byte_range()])
    };
    match given.kind() {
        "dictionary_splat" => Some(keyword_of(content, call)),
        "keyword_argument" if GIVES_KEYWORDS.contains(&name_of(given)?) => {
            let arguments = call.child_by_field_name("arguments")?;
            let mut cursor = arguments.walk();
            let target = (arguments.named_children(&mut cursor))
                .find(|argument| name_of(*argument) == Some("target"))
                .and_then(|target| target.child_by_field_name("value"));
            let called = target.or_else(|| given_first(call));
            let name = called.and_then(python_callee);
            Some((Form::Keyword, called_at(content, called), name))
        }
        _ => None,
    }
}

/// What is called, or what the item of a collection that is called is.
fn called_at(content: &str, called: Option<Node>) -> Through {
    match called.filter(|called| called.kind() == "subscript") {
        Some(item) => through(content, item),
        None => name_at(content, called.and_then(python_callee)),
    }
}

fn name_at(content: &str, name: Option<Node>) -> Through {
    name.map_or(Through::Unnamed, |name| {
        let class = class_called(content, name).unwrap_or(name);
        Through::Class(scalar_start(content, class))
    })
}

/// The functions that the one whose name stands at a position hands keywords to without
/// naming them, as `**given` or in a dictionary it goes into, each by the place of its
/// name.
pub fn hands_keywords_to(content: &str, (line, column): (u32, u32)) -> Vec<(u32, u32)> {
    let handing = || {
        let tree = parse(content, Language::Python)?;
        let at = LineStarts::new(content).byte(line, column)?;
        let function = (tree.root_node())
            .named_descendant_for_byte_range(at, at + 1)?
            .parent()
            .filter(|function| function.kind() == "function_definition")?;
        let mut handed = Vec::new();
        let mut pending = vec![function.child_by_field_name("body")?];
        while let Some(node) = pending.pop() {
            if given_by_value(node).is_some() {
                let called = node.child_by_field_name("function").and_then(python_callee);
                handed.extend(called.map(|called| scalar_start(content, called)));
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        Some(handed)
    };
    handing().unwrap_or_default()
}

/// Where the annotation of what a function gives, whose name stands at a position, names
/// something.
pub fn returned_names(content: &str, (line, column): (u32, u32)) -> Vec<(u32, u32)> {
    let named = || {
        let tree = parse(content, Language::Python)?;
        let at = LineStarts::new(content).byte(line, column)?;
        let function = (tree.root_node())
            .named_descendant_for_byte_range(at, at + 1)?
            .parent()
            .filter(|function| function.kind() == "function_definition")?;
        let mut names = Vec::new();
        let mut pending = vec![function.child_by_field_name("return_type")?];
        while let Some(node) = pending.pop() {
            if node.kind() == "identifier" {
                names.push(scalar_start(content, node));
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
        Some(names)
    };
    named().unwrap_or_default()
}

/// Whether the variable declared at a position is made of `name`, as `pay` is after
/// `pay = logged(charge)`.
pub fn is_made_of(content: &str, (line, column): (u32, u32), name: &str) -> bool {
    let value = || {
        let tree = parse(content, Language::Python)?;
        let at = LineStarts::new(content).byte(line, column)?;
        let declared = (tree.root_node()).named_descendant_for_byte_range(at, at + 1)?;
        let assignment = declared
            .parent()
            .filter(|node| node.kind() == "assignment")?;
        let value = assignment
            .child_by_field_name("right")
            .filter(|right| *right != declared)?;
        let text = &content[value.byte_range()];
        Some(
            text.split(|c| !is_identifier_char(c))
                .any(|word| word == name),
        )
    };
    value().unwrap_or(false)
}

/// What gives the members of an object of JavaScript by their names, or the type of those.
const GIVES_MEMBERS: [&str; 7] = [
    "Object.keys",
    "Object.entries",
    "Object.fromEntries",
    "Object.getOwnPropertyNames",
    "JSON.parse",
    "Reflect.",
    "keyof",
];

/// Whether `content` reads attributes of an object by names it holds as values: a string
/// that is the name of one may then be the attribute.
pub fn reads_by_name(content: &str, language: Language) -> bool {
    if language != Language::Python {
        return GIVES_MEMBERS.iter().any(|gives| content.contains(gives));
    }
    let is_whole = |(at, word): (usize, &str)| {
        !content[..at].ends_with(is_identifier_char)
            && !content[at + word.len()..].starts_with(is_identifier_char)
    };
    let gives = |word: &&str| content.match_indices(*word).any(is_whole);
    GIVES_ATTRIBUTES.iter().any(gives)
        || TAKES_AN_ATTRIBUTE.iter().any(|function| {
            given_to(content, function).any(|arguments| {
                let second = arguments.split(',').nth(1).map(str::trim_start);
                second.is_some_and(|second| second.starts_with(is_identifier_char))
            })
        })
}

/// The last names of the arguments of `call` and of the object it calls a method of.
fn beside(call: Node) -> Vec<Node> {
    let function = call.child_by_field_name("function");
    let object = function.and_then(|function| function.child_by_field_name("object"));
    let mut names: Vec<Node> = object.and_then(last_name).into_iter().collect();
    if let Some(arguments) = call.child_by_field_name("arguments") {
        let mut cursor = arguments.walk();
        let given = arguments.named_children(&mut cursor);
        names.extend(given.filter_map(|argument| match argument.kind() {
            "keyword_argument" => argument.child_by_field_name("value").and_then(last_name),
            _ => last_name(argument),
        }));
    }
    names
}

fn through(content: &str, object: Node) -> Through {
    let at = |node| scalar_start(content, node);
    match object.kind() {
        "identifier" => match class_of_self(content, object) {
            Some(class) => Through::Class(at(class)),
            None => Through::Value(at(object)),
        },
        "attribute" => match object.child_by_field_name("attribute") {
            Some(name) => Through::Value(at(name)),
            None => Through::Unnamed,
        },
        // ty (1.5.0) has the type of an item at the bracket that closes it.
        "subscript" => match object.child(object.child_count().saturating_sub(1)) {
            Some(bracket) => Through::Value(at(bracket)),
            None => Through::Unnamed,
        },
        "call" => {
            if let Some(copied) = copied_by(content, object) {
                return through(content, copied);
            }
            let function = object.child_by_field_name("function");
            let is_super = function.is_some_and(|node| &content[node.byte_range()] == "super");
            match function.and_then(python_callee) {
                Some(_) if is_super => match enclosing(object, "class_definition") {
                    Some(class) => class
                        .child_by_field_name("name")
                        .map_or(Through::Unnamed, |name| Through::Above(at(name))),
                    None => Through::Unnamed,
                },
                Some(callee) => Through::Class(at(callee)),
                None => Through::Unnamed,
            }
        }
        _ => Through::Unnamed,
    }
}

/// What a `call` copies with changes, which its result is one of.
fn copied_by<'t>(content: &str, call: Node<'t>) -> Option<Node<'t>> {
    let callee = (call.child_by_field_name("function")).and_then(python_callee)?;
    if !COPIES_WITH_CHANGES.contains(&&content[callee.byte_range()]) {
        return None;
    }
    given_first(call)
}

/// The first argument of `call`, where it is given by its place.
fn given_first(call: Node) -> Option<Node> {
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let first = (arguments.named_children(&mut cursor)).find(|node| node.kind() != "comment");
    first.filter(|first| {
        !matches!(
            first.kind(),
            "keyword_argument" | "dictionary_splat" | "list_splat"
        )
    })
}

fn last_name(object: Node) -> Option<Node> {
    match object.kind() {
        "call" => object
            .child_by_field_name("function")
            .and_then(python_callee),
        _ => python_callee(object),
    }
}

/// The name of the class whose method takes `object` as what it is called on. ty
/// (1.5.0) gives no type at one without an annotation.
fn class_of_self<'t>(content: &str, object: Node<'t>) -> Option<Node<'t>> {
    let text = |node: Node| &content[node.byte_range()];
    let takes = |function: &Node| {
        parameters(*function)
            .iter()
            .any(|parameter| text(*parameter) == text(object))
    };
    let method = std::iter::successors(object.parent(), Node::parent)
        .filter(|node| matches!(node.kind(), "function_definition" | "lambda"))
        .find(takes)?;
    let first = method.child_by_field_name("parameters")?.named_child(0)?;
    if first.kind() != "identifier" || text(first) != text(object) {
        return None;
    }
    let mut holder = method.parent()?;
    if holder.kind() == "decorated_definition" {
        let mut cursor = holder.walk();
        let is_static = |node: Node| node.kind() == "decorator" && text(node) == "@staticmethod";
        if holder.named_children(&mut cursor).any(is_static) {
            return None;
        }
        holder = holder.parent()?;
    }
    (holder.parent())
        .filter(|class| class.kind() == "class_definition")
        .and_then(|class| class.child_by_field_name("name"))
}

fn enclosing<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    std::iter::successors(node.parent(), Node::parent).find(|node| node.kind() == kind)
}

fn last_child(name: Node) -> Option<Node> {
    name.named_child((name.named_child_count() as u32).checked_sub(1)?)
}

/// Whether [`qualified_names`] may find `name` in `content`, told without parsing
/// it: where it is a whole identifier, and in Python a dot comes before it or a `=`
/// after, or it is all of a string. Lines may end between the two, and a comment that
/// ends one hides what it is, so next to one it may be either.
fn may_qualify(content: &str, language: Language, name: &str) -> bool {
    let is_space = |c: char| c.is_whitespace() || c == '\\';
    content.match_indices(name).any(|(at, _)| {
        let (before, after) = (&content[..at], &content[at + name.len()..]);
        if before.ends_with(is_identifier_char) || after.starts_with(is_identifier_char) {
            return false;
        }
        if language != Language::Python {
            return true;
        }
        let line = before.rfind('\n').map_or(0, |newline| newline + 1);
        let before = before.trim_end_matches(is_space);
        let after = after.trim_start_matches(is_space);
        let is_after_comment = before.len() < line
            && (before.rsplit('\n').next()).is_some_and(|above| above.contains('#'));
        let is_string = before.ends_with(['"', '\'']) && after.starts_with(['"', '\'']);
        before.ends_with('.') || after.starts_with(['=', '#']) || is_string || is_after_comment
    })
}

/// The attributes that `content` names where a server may name nothing though it has
/// the type they are of, told without parsing it: each name before a `=` between a
/// `case` that opens a line and the colon that closes its clause, or in a call
/// that copies with changes, and each string given to what takes an attribute by one.
/// The keywords of a guard, of a call among the arguments and after a variable named
/// `case` are among them.
pub fn attributes_read_past(content: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for (at, word) in content.match_indices("case") {
        let line = content[..at].rsplit('\n').next().unwrap_or_default();
        let clause = &content[at + word.len()..];
        let is_word = !clause.starts_with(is_identifier_char);
        let begins_none = (clause.trim_start()).starts_with(['=', '.', ',', ')', ']', ':']);
        if line.trim_start().is_empty() && is_word && !begins_none {
            read_keywords(clause, ':', &mut names);
        }
    }
    for function in COPIES_WITH_CHANGES {
        for arguments in given_to(content, function) {
            read_keywords(arguments, ')', &mut names);
        }
    }
    for function in TAKES_AN_ATTRIBUTE {
        for arguments in given_to(content, function) {
            read_strings(arguments, &mut names);
        }
    }
    names
}

/// The text from the arguments on of each call of `function`, by its last name.
fn given_to<'a>(content: &'a str, function: &'a str) -> impl Iterator<Item = &'a str> {
    let calls = content.match_indices(function).filter(|(at, _)| {
        let before = &content[..*at];
        !before.ends_with(is_identifier_char)
    });
    calls.filter_map(|(at, word)| content[at + word.len()..].trim_start().strip_prefix('('))
}

/// Add to `names` the strings of `arguments` that are identifiers, up to the bracket
/// that closes them.
fn read_strings(arguments: &str, names: &mut BTreeSet<String>) {
    let mut rest = arguments;
    let mut depth = 0_usize;
    while let Some(first) = rest.chars().next() {
        let length = match first {
            ')' if depth == 0 => return,
            '#' => rest.find('\n').unwrap_or(rest.len()),
            '"' | '\'' => {
                let length = string_length(rest, first);
                let text = rest[..length].trim_matches(first);
                if !text.is_empty() && text.chars().all(is_identifier_char) {
                    names.insert(text.to_string());
                }
                length
            }
            _ => {
                match first {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                first.len_utf8()
            }
        };
        rest = &rest[length..];
    }
}

/// Add to `names` the keywords of `text` up to an `end` in no bracket.
fn read_keywords(text: &str, end: char, names: &mut BTreeSet<String>) {
    let mut rest = text;
    let mut depth = 0_usize;
    while let Some(first) = rest.chars().next() {
        let length = match first {
            _ if first == end && depth == 0 => return,
            '#' => rest.find('\n').unwrap_or(rest.len()),
            '"' | '\'' => string_length(rest, first),
            _ if is_identifier_char(first) => {
                let end = (rest.find(|c| !is_identifier_char(c))).unwrap_or(rest.len());
                let after = rest[end..].trim_start();
                if after.starts_with('=') && !after.starts_with("==") {
                    names.insert(rest[..end].to_string());
                }
                end
            }
            _ => {
                match first {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                first.len_utf8()
            }
        };
        rest = &rest[length..];
    }
}

/// The length of the string literal `text` starts with, which `quote` opens.
fn string_length(text: &str, quote: char) -> usize {
    let mut is_escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        match c {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            _ if c == quote => return at + 1,
            _ => {}
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "\
LIMIT = 1
class Item:
    price = 1
    def save(self, rate):
        local = rate
        self.saved = local
def total(first):
    for each in first:
        print(each.price, \"가😀\", each.price, price=f(price))
";

    #[test]
    fn a_declaration_is_held_by_its_class_module_or_function() {
        let held = |line, column| match holder_of(SOURCE, Language::Python, (line, column)) {
            Some(Holder::Class(class)) => class.name,
            Some(Holder::Module) => "module".into(),
            Some(Holder::Callable(function)) => format!("{}()", function.name),
            Some(Holder::Body) => "body".into(),
            held => format!("{held:?}"),
        };
        let declared = [
            (1, 1, "module"),
            (2, 7, "module"),
            (3, 5, "Item"),
            (4, 9, "Item"),
            (4, 20, "save()"),
            (5, 9, "body"),
            (6, 14, "Item"),
            (7, 5, "module"),
            (7, 11, "total()"),
            (8, 9, "body"),
        ];
        for (line, column, holder) in declared {
            assert_eq!(held(line, column), holder, "{line}:{column}");
        }
    }

    #[test]
    fn a_parameter_is_found_however_it_is_written() {
        let content = "def f(a, b: int, c=1, d: int = 2, *e, g: str, **h: int): ...\n";
        for (name, column) in [("a", 7), ("b", 10), ("c", 18), ("d", 23), ("e", 36)] {
            let found = parameter_of(content, (1, 5), name).unwrap();
            assert_eq!((found.line, found.column), (1, column), "{name}");
        }
        for (name, column) in [("g", 39), ("h", 49)] {
            assert_eq!(parameter_of(content, (1, 5), name).unwrap().column, column);
        }
        assert!(parameter_of(content, (1, 5), "int").is_none());
        assert_eq!(takes_any_keyword(content, (1, 5)), Some(true));
        let named = "def f(a, *, b=1, *c): ...\ng = f\n";
        assert_eq!(takes_any_keyword(named, (1, 5)), Some(false));
        assert_eq!(takes_any_keyword(named, (2, 1)), None);
    }

    /// What `price` is reached through on each line of `content` that reaches it.
    fn reached(content: &str) -> Vec<(u32, Form, Through, Option<String>)> {
        let found = qualified_names(content, Language::Python, "price").into_iter();
        found
            .map(|found| {
                assert_eq!(qualified_at(content, found.at).as_ref(), Some(&found));
                (found.at.0, found.form, found.through, found.by)
            })
            .collect()
    }

    #[test]
    fn what_a_name_is_reached_through_is_where_a_server_says_what_it_is() {
        use Form::*;
        use Through::*;
        let content = "\
a.price
a.b.price
a[0].price
m.C[int](1).price
(a or b).price
price
m.C(price=1)
replace(a.b, price=1)
copy.replace(C(1), price=1).price
\"\".replace(price=1)
match x:
    case m.C(1, k=D(price=2)) if f(price=1): ...
    case a.price | a.price(): ...
getattr(a.b, \"price\", None)
mock.patch.object(C, 'price')
getattr(\"price\", a, \"price\"); other(a, \"price\"); [a, \"price\"]
partial(m.C, price=1); pool.submit(f(), price=1)
f(1, **{\"price\": 1}); f({\"price\": 1}); f(**{\"a\": \"price\"}); f(a={\"price\": 1})
Thread(target=m.g, kwargs={\"price\": 1}); apply(g, kwds={\"price\": 1})
attrgetter(\"a\", 'price')
a[\"price\"]; a.b.get(\"price\"); f()[\"price\"]; a.pop(1, \"price\")
vars(a.b)[\"price\"]; a.__dict__[\"price\"]; asdict(C())[\"price\"]; C.__members__.get(\"price\")
";
        let by = |name: &str| Some(name.to_string());
        let expected = [
            (1, Attribute, Value((1, 1)), by("a")),
            (2, Attribute, Value((2, 3)), by("b")),
            (3, Attribute, Value((3, 4)), by("a")),
            (4, Attribute, Class((4, 3)), by("C")),
            (5, Attribute, Unnamed, None),
            (7, Keyword, Class((7, 3)), by("C")),
            (8, Change, Value((8, 11)), by("b")),
            (9, Change, Class((9, 14)), by("C")),
            (9, Attribute, Class((9, 14)), by("replace")),
            (10, Keyword, Class((10, 4)), by("replace")),
            (12, Pattern, Class((12, 19)), by("D")),
            (12, Keyword, Class((12, 34)), by("f")),
            (13, Attribute, Value((13, 10)), by("a")),
            (13, Attribute, Value((13, 20)), by("a")),
            (14, Attribute, Value((14, 11)), by("b")),
            (15, Attribute, Value((15, 19)), by("C")),
            (16, Text, Unnamed, None),
            (16, Text, Unnamed, None),
            (16, Text, Unnamed, None),
            (16, Text, Unnamed, None),
            (17, Keyword, Class((17, 11)), by("C")),
            (17, Keyword, Class((17, 29)), by("submit")),
            (18, Keyword, Class((18, 1)), by("f")),
            (18, Text, Unnamed, None),
            (18, Text, Unnamed, None),
            (18, Text, Unnamed, None),
            (19, Keyword, Class((19, 17)), by("g")),
            (19, Keyword, Class((19, 48)), by("g")),
            (20, Attribute, Unnamed, None),
            (21, Key, Value((21, 1)), by("a")),
            (21, Key, Value((21, 15)), by("b")),
            (21, Key, Class((21, 31)), by("f")),
            (21, Text, Unnamed, None),
            (22, Attribute, Value((22, 8)), by("b")),
            (22, Attribute, Value((22, 21)), by("a")),
            (22, Attribute, Class((22, 49)), by("C")),
            (22, Attribute, Value((22, 64)), by("C")),
        ];
        assert_eq!(reached(content), expected);
    }

    #[test]
    fn what_a_call_is_given_may_be_what_takes_its_keywords() {
        let content = "job.delay(m.f, g(1), *rest, price=1, key=h, **options)\nprice(price=1)\n";
        let found = qualified_names(content, Language::Python, "price").into_iter();
        let beside: Vec<Vec<String>> = found.map(|found| found.beside).collect();
        assert_eq!(beside, [vec!["job", "f", "g", "h"], vec![]]);
    }

    #[test]
    fn a_keyword_that_a_call_does_not_show_is_of_what_it_hands_it_to() {
        use Form::*;
        use Through::*;
        let content = "\
def forward(a, **given):
    options = {**given, \"b\": 1}
    return m.pay(a, **options)
C(**{\"a\": 1}); C(**{**more}); C(**row()); f(*rest)
partial(pay, **given); replace(a, **given)
sent = logged(pay)
";
        let called = ["pay", "C", "sent"].map(str::to_string).into();
        let given = keywords_given_by_value(content, &called).into_iter();
        let mut given: Vec<_> = given.map(|g| (g.at, g.form, g.through)).collect();
        given.sort_by_key(|(at, ..)| *at);
        let expected = [
            ((3, 21), Keyword, Class((3, 14))),
            ((4, 18), Keyword, Class((4, 16))),
            ((4, 33), Keyword, Class((4, 31))),
            ((5, 14), Keyword, Class((5, 9))),
            ((5, 35), Change, Value((5, 32))),
        ];
        assert_eq!(given, expected);
        assert_eq!(hands_keywords_to(content, (1, 5)), [(3, 14)]);
        let given = "def a() -> \"m.B\" | m.C: ...\ndef d(): ...\n";
        assert_eq!(returned_names(given, (1, 5)), [(1, 22), (1, 20)]);
        assert!(returned_names(given, (2, 5)).is_empty());
        assert!(is_made_of(content, (6, 1), "pay") && !is_made_of(content, (6, 1), "log"));
    }

    #[test]
    fn a_file_reads_by_name_where_a_value_names_an_attribute() {
        for source in [
            "getattr(a, name)",
            "vars(a)",
            "a.__dict__",
            "setattr(a.b, k, 1)",
        ] {
            assert!(reads_by_name(source, Language::Python), "{source}");
        }
        for source in ["getattr(a, \"name\")", "myvars(a)", "getattr", "object(a)"] {
            assert!(!reads_by_name(source, Language::Python), "{source}");
        }
    }

    /// The first parameter of a method is an instance of its class, and of a
    /// class method the class, wherever no other parameter hides it.
    #[test]
    fn what_a_method_is_called_on_is_reached_through_its_class() {
        let content = "\
class A:
    def one(self):
        self.price
        def inner(other):
            self.price
            super().price
        def hiding(self): self.price
        [self.price for _ in x]
    @classmethod
    def two(cls, self): cls.price; self.price
    @staticmethod
    def three(self): self.price
def four(self): self.price
";
        let found = reached(content).into_iter();
        let found: Vec<(u32, Through)> =
            found.map(|(line, _, through, _)| (line, through)).collect();
        let class = Through::Class((1, 7));
        let expected = [
            (3, class),
            (5, class),
            (6, Through::Above((1, 7))),
            (7, Through::Value((7, 27))),
            (8, class),
            (10, class),
            (10, Through::Value((10, 36))),
            (12, Through::Value((12, 22))),
            (13, Through::Value((13, 17))),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn what_is_taken_of_an_import_is_found_by_its_path() {
        let content = "\
shop.Item; shop.Item(1); shop.orders.Item
a.shop.Item; shop().Item; other.Item; shop.item.Box
";
        let set = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        assert_eq!(
            taken_of(content, &set(&["shop"])),
            set(&["Box", "Item", "item", "orders"])
        );
    }

    #[test]
    fn a_file_is_parsed_wherever_a_name_may_be_qualified() {
        for (source, place) in [
            ("print(x.price)\n", (1, 9)),
            ("f(x.\\\n  price)\n", (2, 3)),
            ("f(x.  # why\n  price)\n", (2, 3)),
            ("f(price  # why\n  =1)\n", (1, 3)),
            ("f(price\n  =1)\n", (1, 3)),
            ("getattr(x, \"price\")\n", (1, 13)),
        ] {
            let found = qualified_names(source, Language::Python, "price");
            let places: Vec<(u32, u32)> = found.iter().map(|found| found.at).collect();
            assert_eq!(places, [place], "{source}");
        }
        let content = "price()\nf(price, 1)\n# x\nf(price)\n";
        assert!(!may_qualify(content, Language::Python, "price"));
    }

    #[test]
    fn a_member_is_taken_of_an_object_after_a_dot_or_by_a_pattern() {
        let content = "\
o.price; o?.price(); o[\"price\"]; // o.price
const { price, price: p, [price]: q } = o;
function f({ price = 1 }) { price; }
const made = { price, price: price };
class A { price = 1; constructor(readonly price, cost) { this.price; } }
<A price={1}>price</A>;
\"price\" in o; Reflect.get(o, \"price\"); pick(o, \"price\" as any); [\"price\", \"a price\"];
";
        let taken = qualified_names(content, Language::TypeScript, "price").into_iter();
        let taken: Vec<((u32, u32), Form)> = taken.map(|taken| (taken.at, taken.form)).collect();
        use Form::{Attribute, Text};
        let expected = [
            ((1, 3), Attribute),
            ((1, 13), Attribute),
            ((1, 25), Attribute),
            ((2, 9), Attribute),
            ((2, 16), Attribute),
            ((3, 14), Attribute),
            ((5, 63), Attribute),
            ((7, 2), Attribute),
            ((7, 31), Attribute),
            ((7, 49), Attribute),
            ((7, 67), Text),
        ];
        assert_eq!(taken, expected);
        let is_member = |at| holder_of(content, Language::TypeScript, at).is_some();
        assert!(is_member((5, 11)) && is_member((5, 43)) && is_member((4, 23)));
        assert!(!is_member((5, 50)) && !is_member((3, 10)));
    }

    #[test]
    fn a_keyword_is_told_without_parsing_wherever_one_may_be_read_past() {
        let source = "\
match x:
    case Item(tag=\"a: (\", price=1): pass
    case (
        Item(  # don't: (
            rate = {'k\\': [': v}, cost=C(size=1),
        )
    ) if f(guard=1) and a == b:
        inner(call=1)
    case\\
        Item(after=1): pass
case = Item(assigned=1)
cases(other=1); case(same_line=1)
replace (a, \")\", copied=b(nested=1)); f(beside=1)
irreplace(a, word=1)
attrs.evolve(
    a,
    evolved=1,
)
";
        let names = attributes_read_past(source);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let expected = [
            "after", "copied", "cost", "evolved", "guard", "nested", "price", "rate", "size", "tag",
        ];
        assert_eq!(names, expected);
    }
}
