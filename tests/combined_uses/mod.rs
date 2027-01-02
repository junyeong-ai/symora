//! Uses of declarations made by combining how a thing is come by with how it is
//! used: each pair is a file of its own, so that one an answer neither counts nor tells of
//! is told apart. The marked sample holds each form once, and a form that is answered of
//! one object may be passed over in silence of another.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// A way to come by an `Order`: what the file opens with, what the object is written as,
/// and the code around the line that uses it.
const OBJECTS: [(&str, &str, &str, &str); 14] = [
    ("made", "from shop.core import Order", "Order()", "{}"),
    (
        "through_a_module",
        "import shop.core as c",
        "c.Order()",
        "{}",
    ),
    ("given", "from app.hub import fetch", "fetch()", "{}"),
    ("kept", "from app.hub import fetch\no = fetch()", "o", "{}"),
    (
        "passed_on",
        "from app.far import fetch_far",
        "fetch_far()",
        "{}",
    ),
    (
        "looped",
        "from app.hub import every",
        "o",
        "for o in every():\n    {}",
    ),
    (
        "picked",
        "from app.hub import by_name",
        "by_name()['a']",
        "{}",
    ),
    ("held", "from app.hub import Holder", "Holder().held", "{}"),
    (
        "awaited",
        "import asyncio\nfrom app.hub import later",
        "(await later())",
        "async def go():\n    {}\nasyncio.run(go())",
    ),
    (
        "untyped",
        "from app.hub import fetch",
        "o",
        "def go(o):\n    {}\ngo(fetch())",
    ),
    ("of_any_type", "from app.hub import loose", "loose()", "{}"),
    ("derived", "from app.hub import Special", "Special()", "{}"),
    (
        "own",
        "from app.hub import Special",
        "self",
        "class Mine(Special):\n    def go(self):\n        {}\nMine().go()",
    ),
    (
        "named_in_place",
        "from app.hub import fetch",
        "(o := fetch())",
        "{}",
    ),
];

/// The ways to come by an object of which a copy is made with changes that the file does
/// not show: as many as a hint names.
const COPIED: [&str; 9] = [
    "through_a_module",
    "given",
    "passed_on",
    "looped",
    "held",
    "awaited",
    "untyped",
    "of_any_type",
    "own",
];

/// A way to use the field `{n}` of the object `{o}`.
const FORMS: [(&str, &str); 8] = [
    ("dot", "print({o}.{n})"),
    ("getattr", "print(getattr({o}, '{n}', None))"),
    (
        "getter",
        "import operator; print(operator.attrgetter('{n}')({o}))",
    ),
    ("names", "print([getattr({o}, name) for name in ('{n}',)])"),
    ("vars", "print(vars({o})['{n}'])"),
    (
        "dict",
        "import dataclasses; print(dataclasses.asdict({o})['{n}'])",
    ),
    (
        "change",
        "import dataclasses; print(dataclasses.replace({o}, {n}=5))",
    ),
    (
        "patch",
        "from unittest import mock; mock.patch.object({o}, '{n}', 1)",
    ),
];

/// A way to come by the function `pay`.
const FUNCTIONS: [(&str, &str, &str); 8] = [
    ("imported", "from shop.core import {f}", "{f}"),
    ("through_a_module", "import shop.core as c", "c.{f}"),
    ("renamed", "from shop.core import {f} as pay", "pay"),
    ("assigned", "from app.hub import again_{f}", "again_{f}"),
    ("wrapped", "from app.hub import logged_{f}", "logged_{f}"),
    (
        "handed_on",
        "from app.hub import forward_{f}",
        "forward_{f}",
    ),
    ("local", "from shop.core import {f}\nf = {f}", "f"),
    (
        "renamed_before",
        "from app.alias import build_{f}",
        "build_{f}",
    ),
];

/// A way to come by what makes a `Ticket`.
const MAKERS: [(&str, &str, &str); 5] = [
    ("itself", "from shop.core import Ticket", "Ticket"),
    ("derived", "from app.hub import Pass", "Pass"),
    ("derived_again", "from app.alias import DayPass", "DayPass"),
    (
        "wrapped",
        "from app.hub import logged_ticket",
        "logged_ticket",
    ),
    ("renamed_before", "from app.alias import Seated", "Seated"),
];

/// A way to give the function `{f}` its parameter `{n}`.
const GIVEN: [(&str, &str); 7] = [
    ("keyword", "{f}({n}=2)"),
    ("written", "{f}(**{'{n}': 2})"),
    ("mapping", "options = {'{n}': 2}\n{f}(**options)"),
    (
        "partial",
        "import functools\nfunctools.partial({f}, {n}=2)()",
    ),
    (
        "thread",
        "import threading\nthreading.Thread(target={f}, kwargs={'{n}': 2}).start()",
    ),
    (
        "runner",
        "def run(job, **given):\n    return job(**given)\n\n\nrun({f}, {n}=2)",
    ),
    (
        "unseen",
        "from app.given import rate\n{f}(**rate('unseen'))",
    ),
];

/// A way to come to the global `settle`.
const PATHS: [(&str, &str); 9] = [
    ("imported", "from shop.core import settle\nsettle()"),
    ("starred", "from shop.core import *\nsettle()"),
    ("module", "import shop.core\nshop.core.settle()"),
    ("getattr", "import shop.core as c\ngetattr(c, 'settle')()"),
    (
        "loaded",
        "import sys, shop.core\nsys.modules['shop.core'].settle()",
    ),
    (
        "colon",
        "import pkgutil\npkgutil.resolve_name('shop.core:settle')()",
    ),
    (
        "dotted",
        "import pkgutil\npkgutil.resolve_name('shop.core.settle')()",
    ),
    ("parts", "WAYS = [('shop.core', 'settle')]"),
    (
        "patched",
        "from unittest import mock\nmock.patch('shop.core.settle')",
    ),
];

/// As [`OBJECTS`], of TypeScript, and of JavaScript where the file's extension says so.
const TYPED_OBJECTS: [(&str, &str, &str); 8] = [
    (
        "made.ts",
        "import { Order } from '../lib/core.ts';",
        "new Order()",
    ),
    (
        "given.ts",
        "import { fetchIt } from './hub.ts';",
        "fetchIt()",
    ),
    (
        "awaited.ts",
        "import { later } from './hub.ts';",
        "(await later())",
    ),
    (
        "of_any_type.ts",
        "import { loose } from './hub.ts';",
        "loose()",
    ),
    ("passed_on.ts", "import { far } from './far.js';", "far()"),
    (
        "untyped.js",
        "import { fetchIt } from './hub.ts';\nconst same = (o) => o;",
        "same(fetchIt())",
    ),
    (
        "loaded.ts",
        "const { fetchIt } = await import('./hub.ts');",
        "fetchIt()",
    ),
    (
        "aliased.ts",
        "import { Order } from '@shop/core.ts';\nconst made = (): any => new Order();",
        "made()",
    ),
];

/// As [`FORMS`], of TypeScript and JavaScript.
const TYPED_FORMS: [(&str, &str); 7] = [
    ("dot", "console.log({o}.{n});"),
    ("index", "console.log({o}['{n}']);"),
    ("taken", "const { {n}: taken } = {o};\nconsole.log(taken);"),
    ("copied", "const copy = { ...{o} };\nconsole.log(copy.{n});"),
    ("in", "console.log('{n}' in {o});"),
    ("reflect", "console.log(Reflect.get({o}, '{n}'));"),
    (
        "entries",
        "Object.entries({o}).filter(([key]) => key === '{n}');",
    ),
];

#[derive(Default)]
pub struct Combined {
    /// Each file by its path, in a tree whose package lies in `lib`.
    pub files: BTreeMap<String, String>,
    /// The file below `lib` that declares every name.
    pub declaring: &'static str,
    /// The files that use each.
    pub users: BTreeMap<String, BTreeSet<String>>,
}

impl Combined {
    pub fn typescript() -> Self {
        let mut all = Self {
            declaring: "core.ts",
            ..Self::default()
        };
        let mut fields = String::new();
        for (form, code) in TYPED_FORMS {
            fields += &format!("  {form}_member = 1;\n");
            for (way, opening, object) in TYPED_OBJECTS {
                let name = format!("{form}_member");
                let code = code.replace("{o}", object).replace("{n}", &name);
                let body = format!("{opening}\n{code}\n");
                all.add(&format!("app/u_{form}_{way}"), &name, body);
            }
        }
        for (file, content) in [
            ("package.json", "{\"name\": \"x\", \"type\": \"module\"}\n"),
            (
                "tsconfig.json",
                "{\"compilerOptions\": {\"module\": \"nodenext\", \"target\": \"esnext\", \
                 \"allowJs\": true, \"noEmit\": true, \"allowImportingTsExtensions\": true, \
                 \"paths\": {\"@shop/*\": [\"./lib/*\"]}}, \
                 \"include\": [\"lib\", \"app\"]}\n",
            ),
            (
                "lib/core.ts",
                &format!("export class Order {{\n{fields}}}\n"),
            ),
            (
                "app/hub.ts",
                "import { Order } from '../lib/core.ts';\n\
                 export const fetchIt = (): Order => new Order();\n\
                 export const later = async (): Promise<Order> => new Order();\n\
                 export const loose = (): any => new Order();\n",
            ),
            (
                "app/far.js",
                "import { loose } from './hub.ts';\nexport const far = () => loose();\n",
            ),
        ] {
            all.files.insert(file.to_string(), content.to_string());
        }
        all
    }

    pub fn python() -> Self {
        let mut all = Self {
            declaring: "shop/core.py",
            ..Self::default()
        };
        let mut fields = String::new();
        for (form, code) in FORMS {
            // A hint names ten files at most.
            for (half, objects) in OBJECTS.chunks(7).enumerate() {
                let name = format!("{form}_{half}");
                fields += &format!("    {name}: int = 1\n");
                for (way, opening, object, around) in objects {
                    let used = code.replace("{o}", object).replace("{n}", &name);
                    let body = format!("{opening}\n\n{}\n", around.replace("{}", &used));
                    all.add(&format!("app/u_{form}_{way}.py"), &name, body);
                }
            }
        }
        fields += "    copied: int = 1\n";
        for (way, opening, object, around) in OBJECTS {
            if COPIED.contains(&way) {
                let used = format!("dataclasses.replace({object}, **member())");
                let opening =
                    format!("{opening}\nimport dataclasses\nfrom app.given import member");
                let body = format!("{opening}\n\n{}\n", around.replace("{}", &used));
                all.add(&format!("app/u_copied_{way}.py"), "copied", body);
            }
        }
        let (mut functions, mut others) = (String::new(), String::new());
        let mut aliases = String::new();
        for (given, code) in GIVEN {
            let (function, name) = (format!("pay_{given}"), format!("rate_{given}"));
            functions += &format!("def {function}({name}: int = 1) -> int:\n    return 1\n\n\n");
            others += &format!(
                "again_{function} = {function}\nlogged_{function} = logged({function})\n\n\n\
                 def forward_{function}(**given):\n    return {function}(**given)\n\n\n"
            );
            aliases += &format!("from shop.core import {function} as build_{function}\n");
            for (way, opening, called) in FUNCTIONS {
                let called = called.replace("{f}", &function);
                let code = code.replace("{f}", &called).replace("{n}", &name);
                let body = format!("{}\n\n{code}\n", opening.replace("{f}", &function));
                all.add(&format!("app/u_{given}_{way}.py"), &name, body);
            }
        }
        for (way, opening, called) in MAKERS {
            for (given, code) in [
                ("keyword", "{f}(seat=2)"),
                ("unseen", "from app.given import place\n{f}(**place())"),
            ] {
                let body = format!("{opening}\n\n{}\n", code.replace("{f}", called));
                all.add(&format!("app/u_seat_{given}_{way}.py"), "seat", body);
            }
        }
        for (way, code) in PATHS {
            all.add(
                &format!("app/u_settle_{way}.py"),
                "settle",
                format!("{code}\n"),
            );
        }
        let entry = "[scripts]\nsettle = \"shop.core:settle\"\n".to_string();
        all.add("app/entry.toml", "settle", entry);
        let core = format!(
            "from dataclasses import dataclass\n\n\n@dataclass\nclass Order:\n{fields}\n\n\
             class Ticket:\n    def __init__(self, seat: int = 1) -> None:\n        pass\n\n\n\
             {functions}def settle() -> int:\n    return 1\n"
        );
        let hub = format!(
            "import functools\nfrom typing import Any\n\nfrom shop.core import *\n\n\n\
             def fetch() -> Order:\n    return Order()\n\n\n\
             async def later() -> Order:\n    return Order()\n\n\n\
             def every() -> list[Order]:\n    return [Order()]\n\n\n\
             def by_name() -> dict[str, Order]:\n    return {{'a': Order()}}\n\n\n\
             def loose() -> Any:\n    return Order()\n\n\n\
             class Holder:\n    def __init__(self) -> None:\n        self.held = Order()\n\n\n\
             class Special(Order): ...\n\n\n\
             def logged(job):\n    @functools.wraps(job)\n    def run(*a, **given):\n        \
             return job(*a, **given)\n\n    return run\n\n\n\
             class Pass(Ticket): ...\n\n\nlogged_ticket = logged(Ticket)\n{others}"
        );
        let alias = format!(
            "from app.hub import Pass\nfrom shop.core import Ticket as Seated\n{aliases}\n\n\
             class DayPass(Pass): ...\n"
        );
        for (file, content) in [
            ("ty.toml", "[environment]\nroot = [\"lib\", \".\"]\n"),
            (
                "lib/pyproject.toml",
                "[project]\nname = \"shop\"\nversion = \"0\"\n",
            ),
            ("lib/shop/__init__.py", ""),
            ("lib/shop/core.py", &core),
            ("app/__init__.py", ""),
            ("app/hub.py", &hub),
            ("app/alias.py", &alias),
            (
                "app/given.py",
                "def rate(of: str) -> dict:\n    return {'rate_' + of: 2}\n\n\n\
                 def member() -> dict:\n    return {'cop' + 'ied': 5}\n\n\n\
                 def place() -> dict:\n    return {'se' + 'at': 2}\n",
            ),
            (
                "app/far.py",
                "from app.hub import fetch\n\n\ndef fetch_far():\n    return fetch()\n",
            ),
        ] {
            all.files.insert(file.to_string(), content.to_string());
        }
        all
    }

    fn add(&mut self, file: &str, name: &str, content: String) {
        let users = self.users.entry(name.to_string()).or_default();
        users.insert(file.to_string());
        self.files.insert(file.to_string(), content);
    }

    /// Where `name` is declared, as `file:line:column` from `lib`.
    pub fn place(&self, name: &str) -> String {
        let lines = self.files[&format!("lib/{}", self.declaring)]
            .lines()
            .enumerate();
        let declares = |line: &str| line.contains(name) && !line.contains("return");
        let (index, line) = lines.into_iter().find(|(_, line)| declares(line)).unwrap();
        let column = super::word_column(line, name);
        format!("{}:{}:{column}", self.declaring, index + 1)
    }
}

/// The files an answer lists or names in a hint.
pub fn files_said(page: &Value) -> BTreeSet<String> {
    let items = page["items"].as_array().into_iter().flatten();
    let listed = items.filter_map(|item| item["file"].as_str().map(str::to_string));
    listed.chain(super::files_told(page)).collect()
}
