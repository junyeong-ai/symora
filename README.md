<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/symora_black.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/symora_white.png">
  <img alt="Symora" src="assets/symora_black.png" width="400">
</picture>

# Symora

**AI 코딩 에이전트를 위한 심볼 중심 코드 분석 도구**

텍스트 검색은 글자가 같은 줄을 찾습니다. Symora는 선언이 어디에 있고, 누가 쓰고, 바꾸면 어디까지 영향을 주는지를 JSON으로 답합니다.

[![CI](https://github.com/junyeong-ai/symora/workflows/CI/badge.svg)](https://github.com/junyeong-ai/symora/actions)
[![Rust](https://img.shields.io/badge/rust-1.98.0%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square)](https://github.com/junyeong-ai/symora)

[English](README.en.md) | **한국어**

[빠른 시작](#빠른-시작) · [명령](#무엇을-물을-수-있나요) · [사용 예](#사용-예) · [동작 방식](#동작-방식) · [결과 읽기](#결과-읽기) · [안전한 편집](#안전한-편집) · [에이전트 연결](#에이전트-연결) · [설정](#설정) · [문제 해결](#문제-해결)

---

## 빠른 시작

```bash
# 1. 설치: 바이너리와 Claude Code 스킬
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/symora/main/scripts/install.sh | bash

# 2. 프로젝트에서 language server 확인 (없으면 설치 명령을 알려 줍니다)
cd your-project
symora doctor typescript

# 3. 첫 질문
symora search symbols AuthService
```

## 무엇을 물을 수 있나요?

| 질문 | 명령 |
| --- | --- |
| 이 이름은 어디에 선언돼 있나? | `symora search symbols <이름>` |
| 이 파일에는 무엇이 있나? | `symora symbols <파일>` |
| 이 선언의 소스는? | `symora symbols <파일> --symbol <경로> --body` |
| 이 심볼은 무엇을 하고 무엇과 이어지나? | `symora context <위치> --all` |
| 누가 참조하나? | `symora refs <위치>` |
| 누가 호출하나? | `symora callers <위치>` |
| 이 함수에서 저 함수까지 어떤 호출로 이어지나? | `symora callees <위치> --to <위치>` |
| 바꾸면 어디까지 영향을 주나? | `symora impact <위치>` |
| 내 변경은 어디까지 영향을 주고, 어떤 테스트가 이를 참조하나? | `symora diff-impact` |
| 선언 하나만 바꾸려면? | `symora edit replace-body <파일> --symbol <경로>` |
| 이름을 모두 바꾸려면? | `symora rename <위치> <새 이름>` |

`<위치>`는 `파일:줄[:열]`이고, 줄과 열은 1부터 셉니다. 위치를 모르면 `<파일> --symbol <경로>`로 적습니다.

<details>
<summary><b>전체 명령</b></summary>

| 분류 | 명령 |
| --- | --- |
| 찾기 | `search symbols` `symbols` |
| 탐색 | `def` `typedef` `implementations` `hover` `refs` `callers` `callees` |
| 분석 | `context` `impact` `diff-impact` `diagnostics` |
| 편집 | `edit`(`replace-body` `insert-before` `insert-after` `delete` `pattern`) `rename` |
| 관리 | `doctor` `daemon` `config` `setup` `self` |

옵션은 `symora <명령> --help`에 있습니다. 모든 명령이 받는 옵션은 다음과 같습니다.

| 옵션 | 동작 |
| --- | --- |
| `--format pretty\|compact` | 들여쓴 JSON 또는 필드와 목록 항목을 한 줄에 하나씩 쓰는 JSON. 기본은 터미널이면 `pretty`, 파이프면 `compact`이고, `symbols`와 `search symbols`의 `--body`는 소스를 텍스트로 출력 |
| `--deterministic` | language server에 묻지 않고 파일과 내장 문법으로만 답함 |
| `--check-version <조건>` | 바이너리 버전이 SemVer 조건에 맞지 않으면 실행을 거부 |
| `-q` · `-v` | 오류만 출력 · 디버그 로그를 stderr에 출력 |

</details>

---

## 사용 예

작은 TypeScript 쇼핑몰의 체크아웃에 빈 장바구니 검사를 추가한다고 해봅시다.

```mermaid
flowchart LR
    A["<b>찾기</b><br/>search symbols"] --> B["<b>영향 확인</b><br/>context · impact"]
    B --> C["<b>미리보기</b><br/>edit --dry-run"]
    C --> D["<b>적용</b><br/>--expect-preview"]
    D --> E["<b>점검</b><br/>diagnostics<br/>diff-impact"]
    D -. "conflict: 그사이 파일이 바뀜" .-> C
```

**1. 찾기**: 이름만 알면 됩니다.

```bash
symora search symbols processOrder
```
```json
{
  "count": 1,
  "showing": 1,
  "items": [
    { "name": "processOrder", "name_path": "CheckoutService/processOrder", "kind": "method",
      "file": "src/services/checkout.ts", "line": 12, "column": 9,
      "container": "CheckoutService", "backend": "ast", "score": 1.0 }
  ]
}
```

**2. 영향 확인**: 받은 위치를 그대로 넘깁니다.

```bash
symora callers src/services/checkout.ts:12
```
```jsonc
{
  // "target" 생략
  "count": 3,
  "showing": 3,
  "indexing": "unconfirmed",   // 개수는 하한입니다. "결과 읽기" 참고
  "items": [
    { "name": "runOrderQueue", "kind": "function", "file": "src/jobs/orderWorker.ts",
      "line": 4, "column": 23, "call_site": { "line": 6, "column": 20 } },
    { "name": "handleCheckout", "kind": "function", "file": "src/routes/checkout.ts",
      "line": 4, "column": 23, "call_site": { "line": 5, "column": 19 } },
    { "name": "processesAnOrder", "kind": "function", "file": "tests/checkout.test.ts",
      "line": 5, "column": 23, "call_site": { "line": 7, "column": 19 } }
  ]
}
```

`line`은 호출자가 선언된 줄이고, `call_site`는 실제로 호출하는 자리입니다.

**3. 미리 보고 적용**: 검토한 변경만 적용됩니다.

```bash
symora edit replace-body src/services/checkout.ts --symbol CheckoutService/processOrder \
  --body - --dry-run < new.ts
```
```jsonc
{
  "operation": "replace_body",
  "file": "src/services/checkout.ts",
  "target_symbol": "CheckoutService/processOrder",
  "lines": { "start": 12, "end": 15 },
  "dry_run": true,
  "preview": "@@ -12,4 +12,5 @@\n-  async processOrder(…) …",   // 바뀔 범위 전체의 diff
  "preview_id": "36cd56716e2f4a1e"
  // 일부 필드 생략
}
```
```bash
symora edit replace-body src/services/checkout.ts --symbol CheckoutService/processOrder \
  --body - --expect-preview 36cd56716e2f4a1e < new.ts
```

---

## 동작 방식

```mermaid
flowchart LR
    A["symora 명령"] --> T["<b>tree-sitter</b><br/>이름 검색 · 선언<br/>구문 패턴"]
    A --> D["daemon<br/>서버 세션 재사용"]
    A -. "SYMORA_NO_DAEMON=1" .-> L
    D --> L["<b>language server</b><br/>정의 · 참조 · 호출<br/>이름 변경"]
    T --> F[("지금의 파일")]
    L --> F
```

| 엔진 | 주로 쓰는 명령 | language server |
| --- | --- | --- |
| language server | `refs` `callers` `callees` `context` `impact` `diff-impact` `rename` `def` `hover` `diagnostics` | 필요 |
| tree-sitter | `search symbols` `symbols` `edit` | 없어도 됨 |

- **만들어 둘 인덱스가 없습니다.** 이름 검색은 지금의 파일을 읽으므로 방금 쓴 선언도 찾습니다.
- **daemon은 자동으로 뜹니다.** language server를 계속 띄워 두므로 두 번째 호출부터 빠릅니다. 띄워 두는 서버는 모든 프로젝트를 합쳐 `daemon.max_servers`개까지입니다. daemon을 띄울 수 없는 환경에서는 명령이 직접 실행합니다.
- **여러 프로젝트로 나뉜 저장소도 함께 봅니다.** 언어 서버는 대개 연 파일이 속한 프로젝트만 읽습니다. Symora는 질문과 관련된 다른 프로젝트까지 서버에 읽힙니다. `tsconfig.json`이 따로 있는 TypeScript 패키지, 루트 workspace 밖의 Rust crate, `replace`로 이어진 Go 모듈, `compile_commands.json`이 따로 있는 C/C++ 빌드가 그 대상입니다. `open_windows.go`처럼 다른 운영체제에서만 빌드되는 Go 파일과 `sys.platform`으로 나눈 Python 코드도 봅니다. 그래서 그 안의 참조도 찾고 이름도 함께 바꿉니다. 읽은 프로젝트만큼 서버의 메모리가 늘어나고, clangd는 빌드마다 소스 폴더에 `.cache/clangd` 색인을 남깁니다.
- **서버가 없어도 선언은 읽습니다.** `symbols`는 서버가 답하지 않으면 내장 문법으로 읽고, 어느 쪽인지 `backend`에 적습니다(`document` 또는 `ast`). 선언 하나의 소스를 읽거나 바꿀 때는 처음부터 내장 문법으로 읽으므로 서버를 기다리지 않습니다.
- **모르는 것을 지어내지 않습니다.** 서버에 없는 기능은 `unsupported`로 알리고, 다른 근거로 만든 결과에는 표지를 붙입니다.

### 지원 언어

| 범위 | 언어 |
| --- | --- |
| **내장 문법 포함**: 서버 없이도 심볼 검색, `symbols`, `edit` 가능 | C/C++ · C# · Dart · Go · Java · JavaScript · Kotlin · Lua · PHP · Python · Ruby · Rust · Scala · Shell · Swift · Terraform · TypeScript |
| **language server로 지원** | Clojure · CSS/SCSS · Elixir · Elm · Erlang · F# · Fortran · Haskell · HTML · JSON · Julia · Markdown/MDX · Nix · OCaml · Perl · PowerShell · R · Rego · SQL · TOML · Vue · YAML · Zig |

서버별 설치 여부와 설치 명령은 `symora doctor`가 보여 줍니다. Python은 [ty](https://docs.astral.sh/ty/)가, TypeScript와 JavaScript는 TypeScript 7 이상이 담당합니다.

---

## 결과 읽기

`--body`로 읽은 소스는 `==> 파일:줄:열 경로 (종류) <==` 줄 아래에 파일에 적힌 그대로 나옵니다. 그 밖의 목록은 모두 `count`(찾은 수), `showing`(출력한 수), `items`로 이루어진 JSON입니다. 결과에 한계가 있으면 아래 표지가 붙고, 없으면 붙지 않습니다.

| 표지 | 뜻 | 할 일 |
| --- | --- | --- |
| `truncated` | 일부만 출력했습니다. `count`는 정확합니다 | `hints`가 알려 주는 옵션으로 나머지를 봅니다 |
| `incomplete` · `coverage_gaps` | 읽지 못한 곳이 있어 `count`는 하한입니다 | `hints`의 원인을 먼저 해결합니다 |
| `indexing: "unconfirmed"` | 서버가 프로젝트를 다 읽었는지 알 수 없어 `count`는 하한입니다. rust-analyzer와 ty가 아닌 서버에는 늘 붙습니다 | 다시 실행해도 사라지지 않습니다. 0건을 "없음"으로 읽지 않습니다 |
| `indexing: "partial"` | 이름을 쓰는 파일 가운데 세지 못한 것이 있습니다. 서버가 읽지 못했거나, 명령을 실행한 폴더 밖에 있거나, 가져온 패키지가 설치되지 않았거나, 빌드된 선언 또는 다른 checkout의 사본으로 이어져 원본에 닿지 않는 파일입니다. `count`는 하한입니다 | `hints`가 알려 주는 파일과 해결 방법을 따릅니다. 힌트가 없으면 `rg`로 이름을 마저 찾습니다 |
| `indexing: "timed_out"` | 서버가 준비되기 전에 기다리는 시간이 끝났습니다 | 잠시 뒤 다시 실행합니다 |
| `callers_status: "references_derived"` | 호출자를 참조에서 읽었습니다 | 함수를 값으로 쓴 곳도 호출로 셉니다 |

> [!IMPORTANT]
> **참조 0건은 "쓰이지 않음"이 아닙니다.** 리플렉션, 등록, 직렬화, 외부 사용자, 그리고 타입을 알 수 없는 값(타입 표시가 없는 매개변수, mock)을 거친 사용은 참조로 잡히지 않습니다. Python, TypeScript, JavaScript에서는 import를 따라 그 객체가 닿을 수 있는 파일에 그런 값이 있으면 힌트가 그 파일을 알려 줍니다. Python에서는 `**값`으로 인자를 넘기는 호출과, `"shop.orders.make"`처럼 심볼의 경로를 적은 문자열과 설정 파일도 알려 줍니다. import 없이 객체만 넘겨받는 도우미 함수와 실행 중에 조합하는 이름은 알려 주지 못합니다. 인터페이스나 부모 클래스를 통한 사용도 빠질 수 있으며, Python, Rust, C++에서는 힌트가 어디를 더 조회할지 알려 줍니다. Rust와 C/C++의 매크로 본문, 지금 빌드에서 빠진 `#ifdef`·`#[cfg]`·`//go:build` 코드, 그리고 다른 Python 버전용 분기처럼 실행되지 않는 Python 코드 안의 사용은 세지 못할 수 있으며, 힌트가 그 파일을 알려 줍니다.

실패하면 0이 아닌 코드로 끝나고, stdout에 다음 형식이 나옵니다. `hint`는 할 수 있는 조치가 있을 때만 붙습니다.

```json
{ "error": { "code": "not_found", "message": "File not found: nope.ts", "hint": "…" } }
```

<details>
<summary><b>위치와 심볼을 지정하는 법</b></summary>

| 형식 | 가리키는 대상 |
| --- | --- |
| `파일:줄` | 그 줄의 선언. 본문의 줄이면 그 줄을 감싸는 선언 |
| `파일:줄:열` | 정확히 그 자리의 이름. 호출하는 자리라면 호출된 심볼 |
| `파일 --symbol 이름` | 그 이름의 선언 |
| `파일 --symbol 'Class/method'` · `'*/method'` | 그 경로에 맞는 선언. 바깥 선언부터 적어도 됩니다(`Outer/Class/method`) |
| `파일 --symbol 'Svc[class]'` | 이름이 같은 선언 가운데 그 종류만 |

- `def`, `hover`, `typedef`는 열을 생략하면 1열로 읽으므로 열까지 적으세요. `rename`은 그 줄에 선언이 하나일 때만 열을 생략할 수 있습니다.
- `--symbol`이 여러 선언에 맞으면 고르지 않고 거부하며 후보의 위치를 알려 줍니다.
- Rust의 `impl`, Swift와 Dart의 `extension`은 종류가 `impl`입니다. `Circle[impl]`은 타입이 아니라 그 블록을 가리킵니다.

</details>

<details>
<summary><b>출력 크기</b></summary>

응답은 `output.max_response_chars`(기본 20,000자)에 맞춥니다. 넘치면 소스 본문(`body_omitted`)이나 이름 변경의 diff(`preview_omitted`)를 먼저 빼고, 그래도 넘치면 목록을 줄입니다(`truncated`). `count`는 그대로 두고, 빠진 것을 보는 방법을 `hints`에 적습니다.

</details>

---

## 안전한 편집

| 상황 | Symora의 동작 |
| --- | --- |
| 쓰기 전에 보고 싶을 때 | `--dry-run`이 diff와 `preview_id`를 돌려주고 아무것도 쓰지 않습니다 |
| 검토한 변경만 적용할 때 | `--expect-preview <preview_id>`를 주면, 변경 내용이 미리보기와 다를 때 `conflict`로 거부합니다 |
| 그사이 파일이 바뀌었을 때 | 쓰지 않고 `conflict`로 거부합니다 |
| 선언을 지울 때 | `edit delete --expect-no-references`는 참조가 없다고 확인될 때만 지웁니다 |
| 구문 패턴이 여러 곳에 맞을 때 | `edit pattern`은 쓰지 않고 거부하며 맞는 줄을 알려 줍니다. `--index`로 한 곳이나 전부를 고릅니다 |
| 하위 클래스가 재정의한 메서드의 이름을 바꿀 때 | Python, TypeScript, Rust, C++에서는 `rename`이 재정의 관계에 있는 선언을 함께 바꿉니다. Python에서는 하위 클래스가 `self`로 대입하는 속성과 재정의한 메서드의 같은 매개변수도 함께 바꾸고, 옛 이름이 남는 자리는 `hints`에 적습니다. Go에서는 인터페이스 메서드를 바꿀 때 구현한 메서드가 빠질 수 있고, 빠진 것을 `hints`에 적습니다 |
| 운영체제나 빌드별로 따로 선언한 이름을 바꿀 때 | Go와 Python에서는 `rename`이 같은 사용처가 부르는 선언을 함께 바꾸고, 그대로 둔 선언은 `hints`에 적습니다. Rust와 C/C++에서는 지금 빌드에 들어가는 선언만 바꾸고, 나머지가 있는 파일을 `hints`에 적습니다 |
| 새 이름을 쓸 수 없거나 이미 쓰고 있을 때 | 그 언어의 이름이 될 수 없으면 거부합니다. 같은 자리에서 그 이름을 이미 쓰고 있으면 `hints`가 어디인지 알려 줍니다 |
| 라이브러리가 선언한 이름이나 Python 모듈의 이름을 바꿀 때 | 사용처만 바뀌면 코드가 깨지므로 거부하고, 이름이 정해지는 곳을 알려 줍니다 |
| 이름 변경 대상이 빠졌을 수 있을 때 | `rename`은 적용을 거부합니다. `unconfirmed`일 때만 미리보기를 검토한 뒤 `--accept-unconfirmed`로 적용할 수 있습니다. `timed_out`이면 다시 실행하고, `partial`이면 `hint`대로 빠진 파일을 해결합니다 |
| 이름을 바꾼 뒤 옛 이름이 남았는지 볼 때 | 타입을 알 수 없는 값, 문자열, 주석에는 옛 이름이 남을 수 있고, 진단에도 나오지 않습니다. Python에서는 바꾼 선언의 경로를 적은 문자열과 설정 파일의 줄을 `hints`에 적습니다. 나머지는 `rg --hidden`으로 옛 이름을 찾으세요 |
| 고친 뒤 확인할 때 | `edit`은 문법에 맞던 파일이 편집으로 깨지면 그 위치를 `syntax_error`에 적습니다(C/C++ 제외). 문법 해석기가 아직 모르는 새 문법도 오류로 읽으므로, `confirm`에 적힌 명령으로 확인하세요. `edit`의 `--with-diagnostics`는 그 파일을, `edit replace-body`와 `insert-*`의 `--verify-callers`는 참조하는 파일까지 진단합니다 |

파일 하나는 원자적으로 바뀌지만, 여러 파일을 고치는 `rename`은 하나의 트랜잭션이 아닙니다. 중간에 실패하면 오류가 이미 바뀐 파일을 알려 줍니다.

---

## 에이전트 연결

```bash
symora setup skill
```

Claude Code 스킬을 설치합니다. 설치 스크립트를 썼다면 이미 설치돼 있습니다. 스킬은 바이너리에 들어 있으니, 바이너리를 새 버전으로 바꾼 뒤에는 다시 실행해 스킬도 맞추세요. 셸을 쓸 수 있는 다른 에이전트도 같은 명령을 그대로 실행하면 되고, 지침으로는 [`SKILL.md`](.claude/skills/symora/SKILL.md)를 주면 됩니다.

---

## 읽는 파일

명령을 실행한 폴더 아래에서 git이 추적하는 파일을 읽으므로, 저장소의 맨 위 폴더에서 실행하세요. 하위 폴더에서 실행하면 그 밖의 사용처는 세지 않습니다. Python, TypeScript, JavaScript, Go, Rust에서는 사용처가 있을 수 있는 바깥 파일을 `hints`에 적고, `rename`과 `edit delete --expect-no-references`를 거부합니다.

추적하지 않는 파일은 `.gitignore`에 걸리거나, 숨김이거나, `node_modules`와 `site-packages`에 설치된 것이면 빠집니다. 실행한 폴더에 `.gitignore`가 없으면 `build`, `tmp`처럼 흔히 소스가 아닌 이름의 폴더도 빠집니다. 추적하지 않는 숨김 파일은 `search symbols render --path .storybook`처럼 경로를 지정하면 읽습니다. 추적하는 파일을 빼려면 `.symora/ignore`에 적으세요.

빠진 파일에 있는 참조와 호출은 세지 않습니다. language server가 그런 파일에서 사용처를 찾으면 `hints`에 파일을 적고, `rename`은 그 파일도 고칩니다. 추적하는 파일이라도 Java, C#, PHP, Ruby의 숨김 폴더에 있는 것과, Go에서 별도 모듈이 아닌 숨김 폴더에 있는 것은 세지 못합니다.

내장 문법이 있는 언어는 그 문법으로 읽습니다. 그 밖의 언어는 이름이 적힌 파일만 language server에 묻고, 서버가 없으면 `coverage_gaps`에 적습니다.

선언의 이름이 아닌 글자를 찾을 때는 `rg`를 쓰세요.

---

## 설정

프로젝트의 `.symora/config.toml`, 사용자의 `~/.config/symora/config.toml`, 기본값 순으로 적용됩니다. `symora config init`(사용자 설정은 `--global`)이 모든 키와 기본값을 담은 파일을 만들고, `symora config show`가 지금 적용되는 값을 보여 줍니다. `daemon`의 값은 `symora daemon restart`를 실행해야 적용됩니다.

| 키 | 기본값 | 뜻 |
| --- | --- | --- |
| `lsp.timeout_secs` | 60 | 한 명령이 language server에 쓰는 전체 시간(초) |
| `lsp.refs_limit` · `lsp.calls_limit` | 500 · 100 | 참조 · 호출 목록의 최대 항목 수 |
| `output.max_response_chars` | 20000 | 응답 크기 목표. 0이면 제한하지 않음 |
| `test.file_patterns` · `test.dir_patterns` | 없음 | 기본 규칙에 더해 테스트 코드로 볼 파일 · 디렉터리 |
| `daemon.idle_timeout_mins` | 30 | 쓰지 않는 프로젝트와 서버를 내리기까지의 시간(분). 사용자 설정에서만 읽음 |
| `daemon.max_servers` | 4 | 모든 프로젝트를 합쳐 띄워 둘 language server 수. Python의 `diagnostics`는 서버를 하나 더 씀. 넘으면 실행 중인 명령이 쓰지 않는 서버를 오래된 것부터 내림. 사용자 설정에서만 읽음 |

<details>
<summary><b>language server 바꾸기</b></summary>

```toml
[lsp.servers.typescript]
command = "/path/to/typescript-language-server"
args = ["--stdio"]                                     # 생략하면 기본 서버의 인자를 씁니다
env = { NODE_OPTIONS = "--max-old-space-size=2048" }   # 서버에 더할 환경 변수

[lsp.servers.python.settings.ty.configuration.environment]
extra-paths = ["packages/core/src"]
```

- 섹션 이름은 `symora doctor`가 출력하는 `language` 값입니다.
- `settings`와 `initialization_options`는 기본값에 합쳐집니다. 배열은 통째로 바뀝니다.
- 프로젝트 설정에 같은 언어의 섹션이 있으면 사용자 설정의 그 섹션은 쓰지 않습니다.
- 서버 설정을 바꾸면 다음 요청부터 적용됩니다. 서버는 자신을 띄운 명령의 환경 변수로 실행됩니다. `GOOS`나 `VIRTUAL_ENV`처럼 서버가 읽는 변수를 바꿨을 때는 `symora daemon restart --project`를 실행하세요.
- 잘못된 설정은 적용하지 않고 응답의 `config_errors`로 알립니다.

</details>

---

## 설치와 관리

| 플랫폼 | 지원 |
| --- | --- |
| macOS Apple Silicon · Linux x86_64/aarch64 (gnu) | 사전 빌드 바이너리 |
| 그 밖의 macOS · Linux | 소스 빌드(Rust 필요). 설치 스크립트가 자동으로 바꿔 진행합니다 |
| Windows | 바이너리와 CI 검증이 없습니다. daemon 없이 실행됩니다 |

```bash
symora setup                        # 스킬과 language server를 물어보며 설치
symora setup deps --group core      # Rust · TypeScript · Python · Go 서버 설치
symora self update                  # 최신 버전으로 교체. 이어서 `symora setup skill` 실행

symora self uninstall               # 제거
```

<details>
<summary><b>설치 옵션과 검증</b></summary>

```bash
# 스크립트에 옵션 넘기기
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/symora/main/scripts/install.sh | bash -s -- --no-skill
```

| 옵션 | 동작 |
| --- | --- |
| `--no-skill` | Claude Code 스킬을 설치하지 않음 |
| `--version <버전>` | 특정 버전 설치 |
| `--install-dir <경로>` | 설치 위치(기본 `~/.local/bin`) |
| `--source` | 소스에서 빌드 |
| `--interactive` | 단계마다 물어봄 |
| `--verify-attestations` | GitHub 빌드 출처까지 검증(로그인된 `gh` 필요) |

다운로드는 항상 SHA-256으로 검증합니다. `symora self update`는 `gh`가 있으면 빌드 출처도 검증합니다.

</details>

---

## 문제 해결

| 증상 | 해결 |
| --- | --- |
| 검색 결과가 0건 | 응답의 `hints`와 `coverage_gaps`를 먼저 봅니다 |
| `server_not_installed` | `symora doctor <언어>`가 알려 주는 명령으로 설치합니다 |
| `doctor`가 `installed: true`, `serves: false` | 실행 파일은 있지만 동작하지 않습니다. 버전 관리 도구의 shim인 경우가 많으니 직접 실행해 원인을 봅니다 |
| `conflict` | 파일이 바뀌었거나 다른 작업이 진행 중입니다. 다시 읽고 재시도합니다 |
| `precondition_failed` | 요청한 조건이 맞지 않습니다. `hint`를 따릅니다. 재시도만으로는 풀리지 않습니다 |
| `unsupported` | 서버에 없는 기능입니다. `search symbols`나 `rg`로 대신합니다 |
| `timeout` | 범위를 좁히거나 `lsp.timeout_secs`를 늘립니다 |
| 두 번째 호출도 느림 | 오가는 프로젝트나 한 프로젝트의 언어가 `daemon.max_servers`보다 많으면 서버가 내려갔다가 다시 뜹니다. 사용자 설정에서 값을 올리고 `symora daemon restart`를 실행합니다 |
| daemon이 뜨지 않음 | `symora daemon status`가 이유를 알려 줍니다. 명령은 daemon 없이도 동작합니다 |
| 그 밖의 문제 | `symora -v <명령>`으로 로그를 봅니다 |

---

[개발자 가이드](CLAUDE.md) · [릴리스](https://github.com/junyeong-ai/symora/releases) · [이슈](https://github.com/junyeong-ai/symora/issues) · MIT License
