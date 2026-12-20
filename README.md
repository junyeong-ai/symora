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

| 질문 | CLI | MCP 도구 |
| --- | --- | --- |
| 이 이름은 어디에 선언돼 있나? | `symora search symbols <이름>` | `search_symbols` |
| 이 파일에는 무엇이 있나? | `symora symbols <파일>` | `list_file_symbols` |
| 이 심볼은 무엇을 하고 무엇과 이어지나? | `symora context <위치> --all` | `get_context` |
| 누가 참조하나? | `symora refs <위치>` | `find_references` |
| 누가 호출하나? | `symora callers <위치>` | `find_callers` |
| 바꾸면 어디까지 영향을 주나? | `symora impact <위치>` | `get_impact` |
| 내 변경은 어디까지 영향을 주나? | `symora diff-impact` | `get_diff_impact` |
| 선언 하나만 바꾸려면? | `symora edit replace-body <파일> --symbol <경로>` | `replace_symbol_body` |
| 이름을 모두 바꾸려면? | `symora rename <위치> <새 이름>` | `rename_symbol` |

`<위치>`는 `파일:줄[:열]`이고, 줄과 열은 1부터 셉니다.

<details>
<summary><b>전체 명령</b></summary>

| 분류 | 명령 |
| --- | --- |
| 찾기 | `search symbols` `search content` `search ast` `search index` |
| 개요 | `map summary` `map file` `symbols` |
| 탐색 | `def` `typedef` `implementations` `hover` `refs` `callers` `callees` |
| 분석 | `context` `impact` `diff-impact` `diagnostics` |
| 편집 | `edit`(`replace-body` `insert-before` `insert-after` `delete` `pattern`) `rename` `actions` |
| 관리 | `doctor` `daemon` `config` `setup` `mcp` `self` |

옵션은 `symora <명령> --help`에 있습니다. 모든 명령이 받는 옵션은 다음과 같습니다.

| 옵션 | 동작 |
| --- | --- |
| `--format pretty\|compact` | 들여쓴 JSON 또는 한 줄 JSON. 기본은 터미널이면 `pretty`, 파이프면 `compact` |
| `--deterministic` | language server에 묻지 않고 인덱스, 내장 문법, 파일 검색으로만 답함 |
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
      "container": "CheckoutService", "backend": "index", "score": 1.0 }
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
    { "name": "handleCheckout", "kind": "function", "file": "src/routes/checkout.ts",
      "line": 4, "column": 23, "call_site": { "line": 5, "column": 19 } },
    { "name": "runOrderQueue", "kind": "function", "file": "src/jobs/orderWorker.ts",
      "line": 4, "column": 23, "call_site": { "line": 6, "column": 20 } },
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
    A["CLI"] --> C
    B["MCP 서버"] --> C["공통 명령 계층"]
    C --> D["daemon<br/>서버 세션 재사용"]
    C -. "SYMORA_NO_DAEMON=1" .-> E
    D --> E{{"엔진"}}
    E --> L["<b>language server</b><br/>정의 · 참조 · 호출<br/>이름 변경"]
    E --> I["<b>SQLite 인덱스</b><br/>이름 · 내용 검색"]
    E --> T["<b>tree-sitter</b><br/>선언 · 구문 패턴"]
```

| 엔진 | 주로 쓰는 명령 | language server |
| --- | --- | --- |
| language server | `refs` `callers` `callees` `context` `impact` `diff-impact` `rename` `def` `hover` `diagnostics` | 필요 |
| SQLite 인덱스 | `search symbols` `search content` | 없어도 됨 |
| tree-sitter | `search ast` `map` `edit` | 없어도 됨 |

- **CLI와 MCP의 답은 같습니다.** 둘은 같은 명령 계층을 씁니다.
- **daemon은 자동으로 뜹니다.** language server를 계속 띄워 두므로 두 번째 호출부터 빠릅니다. daemon을 띄울 수 없는 환경에서는 명령이 직접 실행합니다.
- **서버가 없어도 선언은 읽습니다.** `symbols`와 `map file`은 서버가 답하지 않으면 내장 문법으로 읽고, 어느 쪽인지 `backend`에 적습니다(`document` 또는 `ast`).
- **모르는 것을 지어내지 않습니다.** 서버에 없는 기능은 `unsupported`로 알리고, 다른 근거로 만든 결과에는 표지를 붙입니다.

### 지원 언어

| 범위 | 언어 |
| --- | --- |
| **내장 문법 포함**: 서버 없이도 심볼 검색, `symbols`, `edit` 가능 | C/C++ · C# · Dart · Go · Java · JavaScript · Kotlin · Lua · PHP · Python · Ruby · Rust · Scala · Shell · Swift · Terraform · TypeScript |
| **language server로 지원** | Clojure · CSS/SCSS · Elixir · Elm · Erlang · F# · Fortran · Haskell · HTML · JSON · Julia · Markdown/MDX · Nix · OCaml · Perl · PowerShell · R · Rego · SQL · TOML · Vue · YAML · Zig |

서버별 설치 여부와 설치 명령은 `symora doctor`가 보여 줍니다.

---

## 결과 읽기

목록은 모두 `count`(찾은 수), `showing`(출력한 수), `items`로 이루어집니다. 결과에 한계가 있으면 아래 표지가 붙고, 없으면 붙지 않습니다.

| 표지 | 뜻 | 할 일 |
| --- | --- | --- |
| `truncated` | 일부만 출력했습니다. `count`는 정확합니다 | `hints`가 알려 주는 옵션으로 나머지를 봅니다 |
| `incomplete` · `coverage_gaps` | 읽지 못한 곳이 있어 `count`는 하한입니다 | `hints`의 원인을 먼저 해결합니다 |
| `indexing: "unconfirmed"` | 서버가 프로젝트를 다 읽었는지 알 수 없어 `count`는 하한입니다. rust-analyzer가 아닌 서버에는 늘 붙습니다 | 다시 실행해도 사라지지 않습니다. 0건을 "없음"으로 읽지 않습니다 |
| `indexing: "timed_out"` | 서버가 준비되기 전에 기다리는 시간이 끝났습니다 | 잠시 뒤 다시 실행합니다 |
| `stale` | 인덱스를 만든 뒤 바뀐 파일의 결과가 섞여 있습니다 | `symora search index build` |
| `callers_status: "references_derived"` | 호출자를 참조에서 읽었습니다 | 함수를 값으로 쓴 곳도 호출로 셉니다 |

> [!IMPORTANT]
> **참조 0건은 "쓰이지 않음"이 아닙니다.** 리플렉션, 등록, 직렬화, 외부 사용자는 참조로 잡히지 않습니다. 인터페이스나 부모 클래스를 통한 사용도 빠질 수 있으며, Python, Rust, C++에서는 힌트가 어디를 더 조회할지 알려 줍니다.

실패하면 0이 아닌 코드로 끝나고, stdout에 다음 형식이 나옵니다. `hint`는 할 수 있는 조치가 있을 때만 붙습니다.

```json
{ "error": { "code": "not_found", "message": "File not found: nope.ts", "hint": "…" } }
```

그 밖의 필드는 `symora mcp tools`의 도구 설명과 출력 스키마에 있고, CLI 출력에도 그대로 적용됩니다.

<details>
<summary><b>위치와 심볼을 지정하는 법</b></summary>

| 형식 | 가리키는 대상 |
| --- | --- |
| `파일:줄` | 그 줄의 선언. 본문의 줄이면 그 줄을 감싸는 선언 |
| `파일:줄:열` | 정확히 그 자리의 이름. 호출하는 자리라면 호출된 심볼 |
| `--symbol 이름` | 그 이름의 선언 |
| `--symbol 'Class/method'` · `'*/method'` | 그 경로에 맞는 선언 |
| `--symbol 'Svc[class]'` | 이름이 같은 선언 가운데 그 종류만 |

- `def`, `hover`, `typedef`, `rename`은 열을 생략하면 1열로 읽으므로 열까지 적으세요.
- 이름이 여러 선언에 맞으면 `edit`은 고르지 않고 거부하며 후보의 위치를 알려 줍니다.
- Rust의 `impl`, Swift와 Dart의 `extension`은 종류가 `impl`입니다. `Circle[impl]`은 타입이 아니라 그 블록을 가리킵니다.

</details>

<details>
<summary><b>출력 크기</b></summary>

응답은 `output.max_response_chars`(기본 20,000자)에 맞춥니다. 넘치면 소스 본문을 먼저 빼고(`body_omitted`), 그래도 넘치면 목록을 줄입니다(`truncated`). `count`는 그대로 두고, 줄인 목록을 다시 보는 명령을 `hints`에 적습니다.

</details>

---

## 안전한 편집

| 상황 | Symora의 동작 |
| --- | --- |
| 쓰기 전에 보고 싶을 때 | `--dry-run`이 diff와 `preview_id`를 돌려주고 아무것도 쓰지 않습니다 |
| 검토한 변경만 적용할 때 | `--expect-preview <preview_id>`를 주면, 변경 내용이 미리보기와 다를 때 `conflict`로 거부합니다 |
| 그사이 파일이 바뀌었을 때 | 쓰지 않고 `conflict`로 거부합니다 |
| 선언을 지울 때 | `edit delete --expect-no-references`는 참조가 없다고 확인될 때만 지웁니다 |
| 이름 변경 대상이 빠졌을 수 있을 때 | `rename`은 적용을 거부합니다. `unconfirmed`라면 미리보기를 검토한 뒤 `--accept-unconfirmed`로 적용합니다 |
| 고친 뒤 확인할 때 | `--with-diagnostics`는 그 파일을, `edit replace-body`와 `insert-*`의 `--verify-callers`는 참조하는 파일까지 진단합니다 |

파일 하나는 원자적으로 바뀌지만, 여러 파일을 고치는 `rename`과 `actions apply`는 하나의 트랜잭션이 아닙니다. 중간에 실패하면 오류가 이미 바뀐 파일을 알려 줍니다.

---

## 에이전트 연결

| 방식 | 연결 | 알맞은 경우 |
| --- | --- | --- |
| **스킬** | `symora setup skill` | 셸을 쓸 수 있는 Claude Code. 설치 스크립트가 기본으로 설치합니다 |
| **MCP** | `symora setup mcp` | Claude Code(프로젝트의 `.mcp.json`)와 Codex(`~/.codex/config.toml`)를 찾아 연결합니다 |

사용 지침은 둘 다 바이너리에 들어 있어 버전이 늘 맞습니다.

```bash
symora setup mcp --dry-run               # 바꿀 내용만 보기
symora setup mcp --uninstall             # 연결 해제
symora mcp serve                         # stdio로 직접 실행
symora mcp serve --profile read-only     # 쓰기 도구를 숨기고 호출도 거부
symora mcp serve --transport http        # 127.0.0.1:7700
symora mcp tools                         # 도구 목록과 스키마
```

> [!WARNING]
> HTTP 전송에는 인증이 없어 loopback 주소에서만 열립니다. 원격에서 쓰려면 인증 프록시를 앞에 두세요.

---

## 검색 인덱스

심볼과 내용의 인덱스는 프로젝트의 `.symora/store.db`에 저장됩니다. Symora가 만드는 `.symora/.gitignore` 덕분에 커밋되지 않습니다.

| 상황 | 동작 |
| --- | --- |
| git 작업 트리에서 처음 `search symbols`를 실행 | 인덱스를 만들고 답합니다 |
| `--path`로 범위를 지정 | 전체 인덱스를 만들지 않고 현재 파일의 선언을 읽습니다 |
| git 작업 트리가 아님 | 스스로 만들지 않습니다. `symora search index build`로 만드세요 |
| 파일이 바뀜 | 결과에 힌트가 붙습니다. `symora search index build`가 바뀐 파일만 갱신합니다 |
| 프로젝트가 커서 시간 안에 끝나지 않음 | 다음 검색이 이어서 만듭니다. `symora search index build`는 끝까지 만듭니다 |

검색 대상은 `.gitignore`를 따르고, `.symora/ignore`로 더 뺄 수 있습니다. 숨김 파일은 빠지지만 `search content '문구' --path .claude`처럼 경로를 지정하면 읽습니다. 내용 검색은 코드만 찾으므로, 문서와 설정 파일은 `--lang markdown`처럼 형식을 지정하세요.

---

## 설정

프로젝트의 `.symora/config.toml`, 사용자의 `~/.config/symora/config.toml`, 기본값 순으로 적용됩니다. `symora config init`(사용자 설정은 `--global`)이 모든 키와 기본값을 담은 파일을 만듭니다.

| 키 | 기본값 | 뜻 |
| --- | --- | --- |
| `lsp.timeout_secs` | 60 | 한 명령이 language server에 쓰는 전체 시간(초) |
| `lsp.refs_limit` · `lsp.calls_limit` | 500 · 100 | 참조 · 호출 목록의 최대 항목 수 |
| `output.max_response_chars` | 20000 | 응답 크기 목표. 0이면 제한하지 않음 |
| `test.file_patterns` · `test.dir_patterns` | 없음 | 기본 규칙에 더해 테스트 코드로 볼 파일 · 디렉터리 |
| `daemon.idle_timeout_mins` | 30 | 쓰지 않는 프로젝트와 서버를 내리기까지의 시간(분). 사용자 설정에서만 읽음 |

<details>
<summary><b>language server 바꾸기</b></summary>

```toml
[lsp.servers.typescript]
command = "/path/to/typescript-language-server"
args = ["--stdio"]                                     # 생략하면 기본값
env = { NODE_OPTIONS = "--max-old-space-size=2048" }   # 서버에 더할 환경 변수

[lsp.servers.python.settings.python]
pythonPath = "/path/to/project/.venv/bin/python"
```

- 섹션 이름은 `symora doctor`가 출력하는 `language` 값입니다.
- `settings`와 `initialization_options`는 기본값에 합쳐집니다. 배열은 통째로 바뀝니다.
- 프로젝트 설정에 같은 언어의 섹션이 있으면 사용자 설정의 그 섹션은 쓰지 않습니다.
- 서버 설정을 바꾸면 다음 요청부터 적용됩니다. 가상 환경을 새로 만들었을 때는 `symora daemon restart --project`를 실행하세요.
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
symora self update                  # 최신 버전으로 교체

# 제거: MCP 연결을 먼저 해제합니다
symora setup mcp --uninstall
symora self uninstall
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

다운로드는 항상 SHA-256으로 검증합니다. `symora self update`는 `gh`가 있으면 빌드 출처도 검증합니다(v0.21.0부터).

</details>

---

## 문제 해결

| 증상 | 해결 |
| --- | --- |
| 검색 결과가 0건 | 응답의 `hints`와 `coverage_gaps`를 먼저 봅니다. 인덱스가 없다고 하면 `symora search index build` |
| `server_not_installed` | `symora doctor <언어>`가 알려 주는 명령으로 설치합니다 |
| `doctor`가 `installed: true`, `serves: false` | 실행 파일은 있지만 동작하지 않습니다. 버전 관리 도구의 shim인 경우가 많으니 직접 실행해 원인을 봅니다 |
| `conflict` | 파일이 바뀌었거나 다른 작업이 진행 중입니다. 다시 읽고 재시도합니다 |
| `precondition_failed` | 요청한 조건이 맞지 않습니다. `hint`를 따릅니다. 재시도만으로는 풀리지 않습니다 |
| `unsupported` | 서버에 없는 기능입니다. `search symbols`, `search ast`, `search content`로 대신합니다 |
| `timeout` | 범위를 좁히거나 `lsp.timeout_secs`를 늘립니다 |
| daemon이 뜨지 않음 | `symora daemon status`가 이유를 알려 줍니다. 명령은 daemon 없이도 동작합니다 |
| 그 밖의 문제 | `symora -v <명령>`으로 로그를 봅니다 |

---

[개발자 가이드](CLAUDE.md) · [릴리스](https://github.com/junyeong-ai/symora/releases) · [이슈](https://github.com/junyeong-ai/symora/issues) · MIT License
