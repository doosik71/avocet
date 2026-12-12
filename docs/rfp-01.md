# RFP 01

## 1. EBNF 문법의 핵심 누락 보완 (Breaking Change 방지)

현재 `docs/spec/grammar-ebnf.md`에는 실전 애플리케이션 작성 시 곧바로 한계에 부딪히는 기본 문법 세 가지가 비어 있습니다. 첫 공개 전에 문법 규칙에 포함해 두어야 추후 하위 호환성 문제를 피할 수 있습니다.

### ① 제네릭 트레이트 바운드 (``<T: Trait>`` / `where`)

현재 `GenericParams`는 타입 매개변수 이름만 나열할 수 있어(``GenericParams = "<" IDENT { "," IDENT } ">"``), 제네릭 함수 내부에서 특정 트레이트 메서드를 호출할 수 없습니다.

```avocet
// 제안 문법: 제네릭 매개변수에 트레이트 제약 허용
pub fn print_all<T: Printable>(items: [T]) {
    for item in items {
        print(item.format())
    }
}

```

### ② 타입 별칭 (`type` 선언)

현재 `TopLevelDecl`에 타입 별칭이 없어 콜백 함수 시그니처나 중첩된 `Result` 타입을 매번 길게 반복해야 합니다.

```avocet
// 제안 문법: TopLevelDecl에 TypeAliasDecl 추가
pub type Handler = fn(Request) -> Response
pub type DbResult<T> = Result<T, DbError>

```

### ③ 반복문 제어 (`break`, `continue`)

현재 `Stmt` 규칙에는 `WhileStmt`와 `ForStmt`만 정의되어 있고 `break`와 `continue`가 누락되어 있습니다. 파서, 상태 머신, 수치 알고리즘 등을 작성할 때 불필요한 플래그 변수를 만들지 않도록 기본 제어문으로 포함해야 합니다.

---

## 2. 최소 범위의 컴파일 타임 정적 어트리뷰트 (`@derive`, `@repr(C)`)

Avocet은 런타임 데코레이터를 배제하는 대신, 컴파일 타임에 보일러플레이트를 제거하는 정적 어트리뷰트가 필요합니다. 특히 명세서 예시에 등장하는 `json.decode<AppConfig>(raw)` 같은 기능이 리플렉션 없이 AOT 환경에서 동작하려면 컴파일러가 직렬화 코드를 생성할 수 있어야 합니다.

* **`@derive(Eq, Printable, JsonCodec)`:** 구조체·열거형의 동등성 비교, 문자열 포맷팅, JSON 직렬화/역직렬화 `impl`을 HIR 단계에서 자동 생성합니다.
* **`@repr(C)`:** `use c` 및 `ffi { ... }` 블록과 구조체를 제로 카피로 주고받을 때 C ABI 메모리 레이아웃을 보장합니다.

첫 공개 시점에는 사용자 정의 매크로까지 열 필요 없이, **컴파일러 내장 정적 어트리뷰트 3~4종만 고정**해도 실용성과 AI 예측 가능성을 동시에 확보할 수 있습니다.

---

## 3. AI-Native 첫 경험(Day-1 DX) 자동화 (`avocet init`)

Avocet의 가장 강력한 무기는 **AI-JSON 자가 치유 진단**과 내장 MCP 서버(`avocet mcp`)입니다. 하지만 첫 사용자가 새 프로젝트를 만들고 에디터의 AI 에이전트(Claude Code, Cursor, Gemini CLI 등)에 MCP 서버를 수동으로 연결하는 과정이 번거로우면 이 장점을 체감하기 전에 이탈하기 쉽습니다.

* **원클릭 에이전트 환경 구성 (`avocet init`):**
프로젝트 초기화 명령 실행 시 `avocet.toml`과 기본 `src/main.avo`뿐만 아니라, 주요 AI 코딩 도구용 MCP 설정 파일(`.mcp.json`, `.cursor/mcp.json` 등)과 압축 언어 명세 지침(`AGENTS.md`)을 함께 생성하도록 구성합니다.
* **로컬 오프라인 명세 조회 CLI (`avocet spec`):**
MCP를 쓰지 않는 환경이나 CI 파이프라인에서도 AI 에이전트가 단일 명령으로 최신 문법 규칙(`avocet://spec/compact`)과 에러 코드 가이드를 조회할 수 있게 합니다.

---

## 4. `E4017` 미구현 구문 정리 및 AI 자가 치유 패치 완성도 확보

`README.md`에 명시된 대로 현재 `v0.1.0-beta.4`에서는 아직 실행되지 않는 구문을 `check` 단계에서 `E4017`로 보고하고 있습니다. 첫 공개 전에는 다음 두 가지 기준을 충족하는 것이 좋습니다.

* **핵심 튜토리얼·예제 경로의 `E4017` 제로화:** 기본 자료구조(리스트·맵·구조체·열거형), 클로저, `Result`/`?`, `task.scope`, `std.fs`·`std.http`·`std.json` 등 첫 사용자가 바로 실행해 볼 기능에서는 `E4017`이 발생하지 않도록 마감합니다.
* **미지원 기능에 대한 결정적 대안 패치 제공:** 의도적으로 v1.0 이후로 미룬 기능(예: 일부 GPU 백엔드 기능이나 고급 트레잇 기능)을 사용자가 작성했을 때, 단순 "미구현" 에러가 아니라 AI-JSON 응답의 `patch` 필드에 **현재 버전에서 동작하는 우회 코드 패턴**을 함께 제안하도록 다듬습니다.

---

## 우선순위 요약

| 우선순위 | 추가·보완 항목 | 핵심 이유 | 공개 후 수정 난이도 |
| --- | --- | --- | --- |
| **1순위** | EBNF 누락 보완 (`<T: Trait>`, `type`, `break`/`continue`) | 언어 표현력의 기본기이며, 나중에 바꾸면 문법 호환성이 깨짐 | 높음 (Breaking Change) |
| **2순위** | 핵심 경로 `E4017` 해소 및 에러 패치 정비 | 첫 인상과 AI 자가 치유율(벤치마크 KPI)을 결정함 | 낮음 |
| **3순위** | `avocet init`의 MCP·`AGENTS.md` 자동 생성 | Avocet만의 AI-Native 차별점을 설치 직후 1분 안에 전달 | 낮음 |
| **4순위** | 내장 정적 어트리뷰트 (`@derive`, `@repr(C)`) | JSON 직렬화 및 C FFI 실전 코드의 보일러플레이트 제거 | 중간 |
