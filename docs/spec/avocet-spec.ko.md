---
uri: avocet://spec/compact
spec_version: 0.4.13-ko
language: avocet
file_extension: .avo
cli: avocet
phase1_freeze: v0.1.0-alpha.2
phase2_release: v0.1.0-beta.1
phase3a_release: v0.1.0-beta.2
phase3b_release: v0.1.0-beta.3
phase4a_release: v0.1.0-beta.4
target: AI Coding Agents (Vibe Coding / MCP)
approx_tokens: ~3,850
---

# Avocet 언어 압축 명세서 (Compact Specification)

Avocet은 정적 타입·네이티브 컴파일·이기종(CPU, WASM, GPU) 언어다. Python의 간결함, Rust의 메모리 안전성, C의 실행 속도를 결합하되 **명시적 라이프타임(`'a`)과 가비지 컬렉터(GC)가 없다.**

> 참고: MCP 서버(`avocet://spec/compact`)에 컴파일 타임 내장(`include_str!`)되는 공식 단일 진실 공급원은 영문본 [`avocet-spec.md`](avocet-spec.md)입니다. 본 문서는 한국어 개발자·에이전트 참조용 동기화 버전입니다.

## 1. 핵심 원칙 (Golden Rules)

1. **중괄호 블록, 세미콜론 생략:** 블록은 반드시 `{}`로 감싸며 문장 끝 `;`은 쓰지 않는다.
2. **경로 구분자는 `.` (점):** 모듈·열거형·연관 함수 모두 `.`을 사용한다(`std.fs`, `Unit.Celsius`). `::`는 문법 오류다.
3. **논리 연산자는 단어:** `and`, `or`, `not`을 사용한다(`&&`, `||`, `!` 금지).
4. **함수 경계 명시, 내부 추론:** 함수 매개변수와 값을 반환하는 함수의 반환 타입을 명시한다. `()`를 반환하는 함수는 `-> ()`를 생략할 수 있다. 지역 변수(`let`)는 타입을 추론한다.
5. **암묵적 형변환 금지:** 모든 숫자·타입 변환은 생성자 형태로 명시한다(`f64(x)`, `i64(u)`).

---

## 2. 기본 문법 및 타입 치트시트

| 개념 | Avocet 문법 | 비고 |
| :--- | :--- | :--- |
| 불변 / 가변 변수 | `let x = 10` / `let mut y = 0` | 기본 불변 |
| 구조 분해 | `let (a, b) = pair` / `let (x, (y, _)) = f()` | 튜플·이름·`_` 패턴을 중첩해 쓸 수 있다. 매치되지 않을 수 있는 패턴(`Some(v)`, 베리언트, 리터럴)은 `E4012`이며 `match`를 써야 한다 |
| 상수 | `const MAX: u32 = 100` | 타입 명시 필수 |
| 기본 타입 | `i8..i64`, `u8..u64`, `f32`, `f64`, `bool`, `str` | UTF-8 문자열. 정수 리터럴은 타입 범위 안이어야 한다(`E4001`). 리터럴 바로 앞의 `-`는 리터럴의 일부이므로 `-9223372036854775808`은 `i64` 최솟값이다. `i8`~`i32`/`u8`~`u32`의 `+ - * /`, 부호 반전, 복합 대입과 그 타입으로의 변환(`u8(n)`)은 결과가 범위를 벗어나면 `E3021`로 trap한다 |
| 컬렉션 | `[T]` (리스트), `{K: V}` (맵), `(A, B)` (튜플) | 리터럴 `[1, 2]`, `{"a": 1}`, 빈 맵 `{:}` |
| 문자열 보간 | `"val={x}, fmt={y:.2}"` | 중괄호 보간 기본 지원 (`{{`/`}}` 이스케이프). `{...}` 안에 문자열 리터럴 사용 가능 (`"{xs.join(",")}"`) |
| 문자열 이스케이프 | `\n` `\r` `\t` `\0` `\"` `\'` `\\` `\{` `\}`, `\x41`, `\u{AC00}` | `\xHH`는 ASCII(`00`–`7F`)만 나타낸다. `\u{...}`는 유니코드 스칼라 값을 16진수 1~6자리로 쓴다. 그 밖의 이스케이프는 `E1005`다. `\0`은 일반 문자지만 C에서는 그 위치가 문자열 끝이다(`as_c_str`) |
| Optional | `T?` (`Option<T>` 축약), 값은 `none` | `null`/`nil`/`None` 금지 |
| Result | `Result<T, E>` (`Ok(v)` / `Err(e)`) | 모든 실패 경로 명시 (`.map`, `.map_err`) |
| 람다 | `\|a, b\| a + b`, `\|\| expr`, `\|x\| { ... }` | 양방향 타입 추론 지원 |
| 모듈·가시성 | `use std.http` / `use std.json as j` | 모듈 간 접근에는 `pub`이 필요하다(`E4011`). CLI에 `.avo` 경로를 직접 넘기면 `use geo.shapes`는 진입 파일 디렉터리를 기준으로 `geo/shapes.avo`를 찾는다. 현재 매니페스트 빌드에서 `use geo`는 의존 패키지의 진입 모듈을 가리킨다. 다른 모듈의 타입은 모듈 이름이나 별칭으로 한정한다(`sh.Box`, `sh.Shape.Dot(p)`). 해석할 수 없는 `use`는 `E4002`다 |
| 빌드·실행 | `avocet build [--release]` / `avocet run [--release] [-- ARGS]` | Debug는 Cranelift AOT를 사용한다. Release는 지원되는 호스트 프로그램을 MLIR과 LLVM `-O3`로 컴파일하며, 폴백 시 경고와 함께 Cranelift를 사용한다. |
| 진입점 | `pub fn main()` / `pub fn main() -> i32` | 매개변수 없음: 인자는 `std.env.args()`로 읽는다. 반환한 `i32`가 종료 코드이며, `std.process.exit(code)`로 일찍 끝낼 수 있다 |
| API 시그니처 | `pub extern fn read_text(path: str) -> Result<str, str>` | 최상위 메타데이터 선언. `avocet doc`은 `pub` 선언을 포함한다 |
| 패키지 관리 | `Avocet.toml`, `Avocet.lock`, `avocet pkg <init\|add\|lock\|tree>` | 로컬·Git 의존성, 멀티 패키지 워크스페이스 지원 |
| 정규 포매터 | `avocet fmt <paths> [--check]` | 멱등 AST 기반 One-Obvious-Way 포매터 |

### 첫 줄 shebang

`.avo` 소스의 바이트 오프셋 0에서 `#!`로 시작하는 줄을 LF·CRLF 또는 EOF까지 주석처럼 처리한다. 앞에 공백, UTF-8 BOM 또는 다른 줄이 있으면 `#!`에 기존 어휘 규칙을 적용한다. 포매터는 줄 내용을 파일 시작 위치에 보존하고, 진단은 원본 소스 위치를 사용한다. Avocet 도구는 이 줄의 내용을 명령이나 옵션으로 해석하지 않는다. CLI 실행 진입점은 `avocet run`이다. [Week 73 완료 조건](../milestone.md#동결-전-스크립팅-계약)

### 패키지 모듈과 공개 범위

매니페스트 빌드에서는 `use`로 같은 패키지의 `.avo` 파일을 가져올 수 있다. 로컬 import에서는 패키지 진입 파일이 있는 디렉터리를 기준으로 점으로 구분된 경로를 해석한다. 하위 모듈에서 `use`를 사용할 때도 이 기준을 적용한다. `[package].entry`를 지정하면 해당 파일의 디렉터리를 기준으로 삼는다.

선택 항목인 `[package].exports` 배열에는 외부 패키지에 공개할 모듈의 전체 점 경로를 적는다. 목록을 생략하거나 비워 두면 모든 하위 모듈은 패키지 내부에서만 접근할 수 있다. 진입 모듈은 기존대로 `use pricing`으로 가져올 수 있다. 공개 모듈에서도 다른 모듈이 접근할 수 있는 항목은 `pub`으로 선언한 항목이다. 공개 목록에 있는 모듈은 진입 모듈에서 가져오지 않아도 컴파일 대상에 포함한다.

```toml
[package]
name = "pricing"
version = "0.1.0"
exports = ["amounts"]
```

진입 파일이 `src/lib.avo`라면 외부 패키지는 `use pricing.amounts`로 `src/amounts.avo`를 가져올 수 있다. `src/internal.avo` 같은 파일은 해당 모듈 경로를 공개 목록에 추가하기 전까지 `pricing` 패키지 내부에서만 접근할 수 있다.

`use` 경로의 첫 부분이 가져오는 쪽에서 참조할 수 있는 의존 패키지 이름과 일치하면, 전체 경로를 그 패키지에서 해석한다. `use pricing.amounts`는 `pricing` 패키지의 공개 목록에서 `amounts`를 찾는다. 하위 모듈이 없거나 비공개이면 오류를 내며, 가져오는 쪽에 로컬 `pricing/amounts.avo`가 있어도 탐색하지 않는다. 일치하는 패키지 이름이 없을 때 로컬 경로를 탐색한다. 표준 라이브러리와 FFI import는 기존 규칙을 적용한다.

패키지 모듈 간 함수 호출은 네이티브 빌드에서 지원한다. 현재 WebAssembly 빌드는 이런 호출을 만나면 하향 변환 오류를 보고한다.

### 외부 함수 선언

문서에 함수 시그니처를 기록하려면 파일 최상위에서 `[pub] extern [async] fn`을 사용한다. 시그니처에는 제네릭 매개변수, 반환 타입, `requires`·`ensures` 절을 넣을 수 있다. 시그니처나 마지막 계약 절에서 선언을 마치며, 함수 본문과 세미콜론은 생략한다.

```avocet
pub extern fn read_text(path: str) -> Result<str, str>
pub extern async fn get_json<T: Deserialize>(url: str) -> Result<T, str>
pub extern fn sleep(d: Duration)
```

`avocet doc`은 공개 시그니처와 계약 내용을 문서에 포함한다. 컴파일러는 이 선언을 메타데이터로만 처리하므로 호출 가능한 심볼을 등록하거나 계약을 실행하지 않는다. 내장 API를 호출하려면 `use std.fs`처럼 해당 표준 라이브러리 모듈을 가져온다. C와 Python의 함수는 각각 `use c`와 `use py`로 가져온다. [제로 코스트 C / Python FFI](#7-제로-코스트-c--python-ffi)

### 제어 흐름 및 데이터 정의

```avocet
pub struct User {
    pub id: u64
    pub name: str
    pub age: u8 = 0            // 기본값 지원
    invariant age <= 150       // 생성·직접 필드 대입 시 검증
}

pub enum Status {
    Active
    Suspended(str)
}

pub enum Maybe<T> {              // 제네릭 enum: `Maybe.Just(5)`의 타입은 `Maybe<i64>`
    Just(T)
    Nothing
}

pub struct Box<T> {
    value: T
}
let b = Box<str> { value: "a" } // 구조체 리터럴의 명시적 타입 인자
let mut t = (1, "one")
t.0 = 2                          // 튜플 원소 대입(공유 중이면 copy-on-write)

pub trait Display {
    fn show(self) -> str
}

impl Display for User {
    fn show(self) -> str {
        return "{self.name} (#{self.id})"
    }
}

// if와 match는 값을 반환하는 표현식
let label = match status {
    Status.Active       => "ok"
    Status.Suspended(r) => "blocked: {r}"
}

for item in items { ... }
while cond { ... }
```

### 기본 라이브러리 (`std.core`, `std.collections`, `std.arena`, `std.fs`, `std.path`, `std.time`, `std.env`, `std.io`, `std.process`)

내장 메서드는 `use` 없이 씁니다. 리스트 메서드는 모두 새 값을 반환하며 `push`만 리스트를 변경합니다. `map`·`filter` 등에 넘기는 클로저는 지역 변수를 캡처할 수 있지만 `return`이나 `?`는 쓸 수 없습니다(`E4015`). 없는 메서드를 호출하면 `E4008`이 나며, 다른 언어에서 흔히 쓰는 이름(`length` → `len`, `to_uppercase` → `to_upper`)에는 안전한 이름 변경 패치가 붙습니다.

| 수신자 | 메서드 |
| :--- | :--- |
| `str` | `len`, `is_empty`, `contains`, `starts_with`, `ends_with`, `find(s) -> i64?`, `trim`, `trim_start`, `trim_end`, `to_upper`, `to_lower`, `replace(from, to)`, `repeat(n)`, `split(sep) -> [str]`, `lines`, `chars`, `slice(start, end)`(바이트 오프셋), `compare(s) -> i64`, `parse_int() -> i64?`, `parse_float() -> f64?`, `pad_left(width, fill)`, `pad_right(width, fill)`. `<`/`<=`/`>`/`>=`로 문자열을 비교합니다 |
| 숫자 | `to_str`, `abs`, `min(x)`, `max(x)`, `clamp(lo, hi)`. 부동소수점은 `to_fixed(digits)`도 지원합니다 |
| `[T]` | `len`, `is_empty`, `push`, `get(i) -> T?`, `first`, `last`, `contains`, `index_of -> i64?`, `slice(start, end)`, `concat`, `reversed`, `sorted`(숫자·`bool`·`str`), `sort_by(\|a, b\| a < b)`(안정 정렬), `sum`, `min`/`max -> T?`, `join(sep)`(`[str]`), `map`, `filter`, `any`, `all`, `count`, `find -> T?`, `fold(init, \|acc, x\| ...)` |
| `Pool<T>` | `Pool.new<T>()`, `Pool.with_capacity<T>(n)`, `insert(v) -> Id<T>`, `get(id) -> T?`, `set(id, v) -> bool`, `remove(id) -> T?`, `contains`, `len`, `is_empty`, `clear` |
| `Id<T>` | `index`, `generation`(`u32`), `==`. `Id<T>?`는 할당 없이 표현됩니다 |
| `std.fs` | `read_text`, `read_lines`, `write_text`, `write_new`, `append_text`, `exists`, `is_file`, `is_dir`, `create_dir`(상위 디렉터리 포함), `list_dir`(정렬됨), `file_size`, `modified_ms`, `copy`, `rename`, `rename_new`, `remove_file`, `remove_dir`, `remove_dir_all`, `temp_dir`, `current_dir`. 실패할 수 있는 호출은 `Result<T, str>`를 반환하며 오류 문자열은 `NotFound: `, `PermissionDenied: `, `AlreadyExists: `, `DirectoryNotEmpty: ` 같은 고정된 종류 이름으로 시작합니다. `write_text`와 `rename`은 기존 대상을 덮어쓰고, `write_new`와 `rename_new`는 `AlreadyExists: `로 실패하며 대상을 건드리지 않습니다(한 번의 원자적 단계이며, Windows 밖에서 `rename_new`는 파일만 옮깁니다) |
| `std.path` | 디스크를 읽지 않는 문자열 연산이며 모든 OS에서 `/`를 씁니다: `join`, `parent -> str?`, `file_name`, `stem`, `extension`, `with_extension`, `is_absolute`, `normalize`, `components`, `to_native`, `separator` |
| `std.env` | `args() -> [str]`(프로그램 경로와 각 인자를 UTF-8로 담으며, JIT `test`에서는 `[소스 파일]`), `var(name) -> str?` |
| `std.io` | `eprint(text)`, `eprintln(text)`: 버퍼 없이 표준 오류에 씁니다. `print`는 표준 출력에 씁니다. `read_line() -> Result<str?, std.io.IoError>`는 표준 입력을 읽습니다 |
| `std.process` | `exit(code)`: 표준 출력을 비우고 종료 코드 `code`로 프로세스를 끝내며, 남은 `defer` 본문은 실행하지 않습니다. 본문은 `return` 대신 이 호출로 끝나도 됩니다. `avocet test`에서는 실행 전체가 끝납니다 |
| `std.time` | `now() -> Instant`, `unix_ms()`, `sleep(d)`, `sec`/`ms`/`us`/`ns(n)`, `secs_f64(x) -> Duration`. `Duration`: `+`, `-`, `==`, `<`, `as_nanos`/`as_micros`/`as_millis`/`as_secs`, `as_secs_f64`, `mul`, `div`, `abs`, `"{d}"` → `1.5s`. `Instant`: `elapsed`, `since(earlier)`, `plus(d)`, `<` |

문자열 보간의 서식 지정자는 `{value:[[fill]align][+][0][width][.precision][type]}`입니다. 정렬은 `<` `>` `^`, 타입은 정수용 `x` `X` `b` `o`와 부동소수점용 `e`(지수 표기)입니다. `str`과 `bool`에는 채움 문자·정렬·너비만 쓸 수 있습니다. 잘못된 지정자는 `E4016`입니다.

모듈 함수는 `std.fs.read_text(p)`로 부르거나 `use std.fs` 뒤에 `fs.read_text(p)`로 부른다. `std.fs`, `std.path`, `std.time`은 네이티브 타깃과 `wasm32-wasip2` 컴포넌트에서 실행된다. 게스트의 파일 접근에는 호스트가 미리 열어 준 디렉터리가 필요하다. 게스트의 `fs.temp_dir()`는 `/tmp`를 반환하므로 임시 파일을 쓰려면 호스트가 `/tmp`를 열어 주어야 한다. `std.io.read_line`도 `wasm32-wasip2`에서 실행된다. `std.env`, `std.process`, `std.io`의 표준 오류 출력은 네이티브 타깃에서 지원한다.

### 표준 입력

동기 `std.io.read_line()`은 네이티브에서는 프로세스의 표준 입력을, `wasm32-wasip2`에서는 호스트가 제공하는 표준 입력을 읽는다. 빈 줄은 `Ok(Some(""))`, 읽은 바이트가 없는 상태의 EOF는 `Ok(none)`이다. LF와 CRLF를 제거하며, 줄바꿈 없이 끝난 마지막 줄은 한 번 반환한다. 읽기 실패와 유효하지 않은 UTF-8은 `std.io.IoError.message`에 오류 종류와 상세 내용을 담아 반환한다. 유효하지 않은 UTF-8의 종류는 `InvalidData`다. MCP·LSP 서버가 실행하는 테스트에서 표준 입력을 읽으면 `Unsupported` 오류를 반환한다.

### 서브프로세스 (Week 74 예정)

비동기 `std.process.run`을 네이티브에 추가한다. 실행 파일을 인자 배열과 함께 직접 실행하며 선택적으로 입력 바이트를 받는다. 입력을 모두 쓰면 자식의 표준 입력을 닫고, 입력이 생략되면 즉시 닫는다. 입력을 쓰는 동안 stdout과 stderr를 각각 크기 제한이 있는 바이트 버퍼로 동시에 읽는다. 실행이 완료되면 종료 상태와 수집한 출력을 반환한다. 종료 상태에는 0이 아닌 종료 코드와 호스트가 보고한 시그널 종료도 포함한다. 시작·I/O 실패, 출력 상한 초과, 타임아웃은 오류로 반환한다. I/O 실패·타임아웃·출력 상한 초과·취소 시 정리를 끝내기 전에 직접 자식을 종료하고 회수한다. `wasm32-wasip2`에서 서브프로세스 실행은 미지원으로 진단한다.

[완료 조건](../milestone.md#동결-전-스크립팅-계약)

### JSON (`std.json`)

`encode<T: Serialize>(value: T) -> str`과 `decode<T: Deserialize>(text: str) -> Result<T, JsonError>`는 컴파일 시 결정한 타입 레이아웃을 사용한다. `encode`는 `T`를 추론하고 `decode<T>`는 타입을 명시한다. 컴파일러는 타입 구조를 기준으로 두 마커 트레이트를 판정한다. `use std.json` 이후 `fn to_json<T: json.Serialize>(value: T) -> str`처럼 제네릭 제약으로 사용할 수 있다.

네이티브 코덱은 `null`에 대응하는 유닛, 불리언, 문자열, `i64`와 `u32` 이하의 정수, 부동소수점, 스칼라 또는 문자열 리스트, 그리고 이 스칼라·문자열·리스트의 튜플을 지원한다. 문자열 키 맵의 값으로 스칼라, 문자열, 리스트, 중첩 맵을 사용할 수 있으며 정수는 `i64`를 지원한다. 구조체 필드는 `()`, `bool`, `i64`, `f32`, `f64`, `str`, 이 타입들의 리스트(`()` 제외), 중첩 구조체를 지원한다. 구조체는 구체적이고 재귀가 없어야 하며 8단계까지 중첩할 수 있다. 스칼라 또는 스칼라 리스트 옵셔널은 `null` 또는 내부 값으로 인코딩한다. 옵셔널 디코딩, 옵셔널 구조체 필드, 열거형, 제네릭 구조체, 함수 값, WebAssembly는 현재 지원하지 않는다.

구조체 필드는 선언 순서대로 인코딩하고 맵 키는 바이트 순서대로 정렬한다. 역직렬화할 때는 기본값이 선언된 필드도 입력에 포함되어야 한다. 알 수 없는 필드, 중복 필드나 맵 키, 잘못된 JSON, 범위를 벗어난 숫자는 `Err(JsonError)`를 반환한다. `JsonError`의 `msg: str`, `line: i64`, `column: i64`는 파서의 메시지와 위치를 담는다. 유한하지 않은 부동소수점은 `null`로 인코딩한다. 디코딩으로 생성한 구조체에는 생성 불변식을 적용하며, 위반 시 기존 계약 오류 `E3014`를 발생시킨다.

코어 WebAssembly의 `print`는 WASI Preview 1 `fd_write`로 출력한다. WASI Preview 2 컴포넌트는 그 출력을 Preview 2 표준 출력 스트림에 연결하며, 공개 함수를 canonical ABI로 내보낸다. `print`는 문자열, 부호 있는 정수, 불리언을 지원한다. 게스트는 리스트·문자열·열거형 페이로드·풀을 확장 가능한 선형 메모리에 저장한다. 일반 힙 회수, 부동소수점 출력, 명시적 보간 포맷, WASM `std.par` 커널은 후속 작업이다.

```avocet
let names = scores.filter(|s| s.points > 5).sort_by(|a, b| a.points > b.points).map(|s| s.name)
let line = names.join(", ")
print("{line} | {total:>6} | {ratio:.2} | {code:04x}")

let mut graph = Pool.new<Vertex>()
let a = graph.insert(Vertex { edges: [] })
graph.remove(a)                       // 이제 `a`는 무효 핸들: graph.get(a) == none
```

---

## 3. 메모리 모델 및 배타적 접근 규칙 (MVS + Perceus)

Avocet은 **가변 값 의미론(Mutable Value Semantics)** 과 컴파일러 자동 참조 카운팅(Perceus) 및 제자리 재사용(FBIP)을 사용한다.

1. **참조는 2급 시민:** 포인터나 참조(`&T`, `&mut T`)를 구조체 필드에 저장하거나 함수에서 반환할 수 없다.
2. **값 전달 + `mut` 매개변수:**
   - 일반 매개변수(`x: User`)는 읽기 전용 빌림으로 전달되며 복사 비용이 없다.
   - 호출자의 변수를 직접 수정할 때만 `mut`를 붙인다(`fn inc(x: mut i64)`).
3. **배타적 가변 접근 (Aliasing 금지 — `E2041`):**
   - 동일 변수를 한 함수 호출의 두 개 이상 `mut` 인자로 동시에 넘길 수 없다.
   - `transfer(acc, acc, 100)` → 컴파일 에러. 독립 사본이 필요하면 `acc.clone()`을 명시한다.
4. **독립된 값 (copy-on-write):** 값을 대입·전달·저장하면(`let b = a`, 인자, 필드, 원소, `Some(a)`) 하나의 객체를 공유하며 복사하지 않는다. 제자리 갱신은 그 갱신이 지칭하는 바인딩에만 반영된다. 제자리 갱신은 다음과 같다.
   - 필드·원소 대입(복합 대입과 중첩 대입 포함, `o.inner.items[i] += 1`)
   - `push`
   - `Pool`의 `insert`/`set`/`remove`/`clear`
   - `mut` 매개변수를 통한 갱신

   갱신 경로에 있는 레코드·튜플·리스트·풀 가운데 다른 바인딩도 가진 것은 먼저 복사된다. 복사는 한 단계만 이루어지며, 자식에는 참조가 하나 더해진다. 갱신은 그 사본에 적용된다. 다른 바인딩이 갖지 않은 값은 복사 없이 제자리에서 갱신된다(Perceus/FBIP). 문자열은 불변이다. JIT, 네이티브 실행 파일, WebAssembly 모든 대상에서 동작이 같다.
5. **포인터 순환 없음:** 값은 값만 담으며 바인딩에 대한 참조를 담지 않는다. `a.next = Some(a)`는 대입 직전의 `a` 값을 저장한다. `Some(a)`가 그 값을 갖고 있으므로 갱신 전에 `a`가 먼저 복사되기 때문이다. 결과는 순환이 아니라 두 노드의 사슬이다. 모든 객체 그래프에는 순환이 없고, 참조 카운팅이 이를 빠짐없이 회수한다. 순환 그래프는 표준 라이브러리 아레나 `std.arena.Pool<T>`와 값 핸들 `Id<T>`로 표현한다.
6. **클로저:** 컬렉션 어댑터의 인라인 클로저는 호출 중 실행되며 감싼 함수의 지역 변수에 접근한다. `std.par`의 인라인 클로저는 순수해야 한다. 클로저 값은 저장·전달·반환할 수 있으며, 생성 시 불변 바인딩의 스냅숏을 캡처한다. 힙 값은 Perceus 참조를 공유한다. `mut` 바인딩과 태스크 스코프 핸들은 캡처할 수 없다. copy-on-write로 이전 스냅숏을 보존하고 갱신으로 소유권 순환이 생기는 것을 방지한다.
7. **외부 경계:** 네이티브 `py.Object` 래퍼는 Python 참조 하나를 소유한다. 마지막 Perceus 참조를 해제할 때 GIL을 잡고 `Py_DecRef`를 호출한다. C 핸들은 `defer ffi { ... }`로 해제한다. 외부 경계를 넘는 값은 사본 또는 호출·뷰가 끝날 때까지 고정된 빌림이다. 고정된 값은 갱신 전에 복사한다.

네이티브 맵의 키는 `i64`, `bool`, `str`이다. 리터럴에서 키가 중복되면 마지막 값을 보관한다. `m[key]`는 키가 없을 때 트랩을 발생시킨다. 가변 맵의 원소에 대입하면 copy-on-write로 삽입하거나 교체한다. `m.len`은 항목 수다.

---

## 4. 에러 처리 및 Null 안전성

- **예외 없음:** `throw`, `try`, `catch`, `finally`가 없다.
- **`?` 전파 연산자:** `Result<T, E>`나 `T?` 뒤에 붙여 실패 시 즉시 상위 함수로 반환한다.
- **`??` 기본값 연산자:** `let port = opt_port ?? 8080`
- **완전성 검사:** `match`는 모든 `enum` 분기(또는 `_`)를 빠짐없이 처리해야 한다. `E4012`는 빠진 경우를 중첩 패턴까지 적는다(예: `Some(Ev.Key(_))`).

```avocet
pub fn read_port(path: str) -> Result<i32, AppError> {
    let raw = std.fs.read_text(path).map_err(|_| AppError.Io)?
    let cfg = std.json.decode<Config>(raw).map_err(|e| AppError.Parse(e.msg))?
    return Ok(cfg.port)
}
```

---

## 5. 계약(Contract) 및 인라인 테스트

- `requires <expr>`: 함수 진입 전 호출자가 보장해야 하는 사전 조건 (MLIR 루프 경계 검사 제거에도 활용).
- `ensures <expr>`: 함수 종료 시 보장되는 사후 조건. `old(expr)`로 진입 시점 값, `result`로 반환값 참조.
- `invariant <expr>`: 네이티브 실행 시 구조체 생성과 직접 필드 대입에서 검사한다. 메서드 내부의 대입도 검사 대상이며, 위반 시 `E3014`가 발생한다.
- 네이티브 코드의 정수 `/`, `%`, `/=`에서 제수가 0이면 `E3020`이 발생한다.
- 64비트보다 좁은 크기 지정 정수(`i8`~`i32`, `u8`~`u32`)의 산술 결과나 그 타입으로의 변환(`u8(n)`) 결과가 타입 범위를 벗어나면 `E3021`(`integer_overflow`)이 발생한다.
- `test "<설명>" { ... }`: 소스 파일 내부에 작성하며 `assert <expr>`로 검증. 컴파일되지 않는 테스트(블록 안의 오류, 코드 생성이 지원하지 않는 구문)는 진단과 함께 그 테스트만 실패하고 나머지 테스트는 실행된다. 테스트 밖의 오류는 실행을 멈춘다.

```avocet
pub fn withdraw(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures  balance == old(balance) - amount
    ensures  result == balance
{
    balance -= amount
    return balance
}

test "출금 검증" {
    let mut b = 1000
    assert withdraw(b, 400) == 600
    assert b == 600
}
```

---

## 6. 동시성, 리소스 정리 및 이기종 병렬 처리

### 6.1. 구조적 동시성 & `defer`

네이티브 백엔드는 정수, 불리언, 문자열과 지원되는 힙 레이아웃 등 한 워드에 담을 수 있는 값으로 코루틴 프레임을 생성한다. `await f()`는 호출한 스레드에서 피호출 함수를 폴링한다. 양수 `n`의 `task.sleep_ms(n)`는 프레임을 일시 중단하고, `task.is_cancelled()`는 현재 작업의 취소 토큰을 읽는다. 네이티브 태스크 호출은 불변 캡처를 사용하는 인라인 클로저와 실행을 중단하지 않는 `defer` 본문을 지원한다. 지원 범위 밖의 네이티브 타입과 연산은 `check`에서 `E4017`로 진단한다.

- **구조적 동시성:** 비동기 병렬 실행은 반드시 `task.scope` 블록 내에서 `s.spawn(...)`으로 생성한다. 스코프를 탈출하는 고아 태스크는 컴파일 타임에 차단(`E2044`)된다.
- **자동 원자적 RC 승격:** `s.spawn(...)` 경계를 통과하는 객체 트리는 비원자적(`kind=00`)에서 원자적(`kind=01`) 참조 카운팅으로 자동 승격된다.
- `s.cancel()`은 모든 자식 태스크에 취소를 요청한다. 자식이 `Err`를 반환하면 형제 태스크에도 취소를 요청한다. 스코프가 끝나면 진행 중인 태스크를 취소하고 정리가 끝날 때까지 기다린다. 태스크는 실행 중단 지점에서 취소에 응답한다.
- **`defer` 정리:** 스코프 종료(정상 반환·`?` 에러 전파·태스크 취소 포함) 시 역순(LIFO) 실행된다.
- `task.timeout(ms, || ...)`은 기한이 지나면 콜백을 취소하고 종료를 기다린다. 네이티브 콜백이 `Result`를 반환하는 경우 오류 타입은 `str` 또는 `Timeout(str)` 변형이 있는 열거형이다.
- `std.fs.read_text_async(path)`와 `std.fs.write_text_async(path, text)`는 워커 풀에서 블로킹 파일 I/O를 실행하고 대응하는 동기 함수와 같은 `Result` 타입을 반환한다.
- 네이티브 `std.net`은 TCP·TLS 리스너와 스트림을 제공한다. 네이티브 `std.http`는 HTTP/1.1·HTTP/2 클라이언트와 서버를 제공한다. 태스크를 취소하면 소켓 대기도 중단되며 실패할 수 있는 작업은 `Result<T, str>`을 반환한다. [네트워킹 API](../../stdlib/std/network.md)

```avocet
pub async fn fetch_pair(url_a: str, url_b: str) -> Result<(str, str), str> {
    return await task.scope(|s| async {
        let t1 = s.spawn(|| std.http.get_text(url_a))
        let t2 = s.spawn(|| std.http.get_text(url_b))
        return Ok((await t1?, await t2?))
    })
}
```

### 6.2. MLIR 데이터 병렬화 (`std.par`) — CPU SIMD & GPU 오프로드

계산 커널에는 `std.par` (`map`, `zip_map`, `reduce`)를 사용한다. MLIR 백엔드가 이를 CPU SIMD(AVX/NEON) 또는 GPU 커널로 하강한다.

- **GPU 커널 안전 규칙 (`E5010: dynamic_rc_in_kernel`):** `std.par.*` 클로저 내부에서는 동적 힙 할당·RC 연산·문자열 생성을 금지하고 순수 스칼라 연산만 허용한다.
  - **허용:** 수치 리스트 원소, 캡처된 스칼라, 스칼라 연산, 같은 규칙을 지키는 함수 호출.
  - **거부:** 문자열, 리스트·맵·구조체·튜플·클로저·`Some`·`Ok` 생성, 힙 값 캡처, `print`, C·Python 호출, 클로저 호출, 중첩 `std.par`.
  - **힙 값 캡처 해결:** 스칼라를 호스트에서 먼저 읽는다(`let g_scale = g.scale`). `E5010` 패치가 이를 자동으로 적용한다.
- **GPU 아웃라이닝:** `avocet emit-mlir --gpu`는 원소별 커널을 `gpu.module`로 분리하고 다음 코드를 생성한다.
  - NVIDIA PTX (`--emit-ptx`, `--emit-nvvm`)
  - Vulkan·WebGPU용 SPIR-V (`--emit-spirv`)
  - Metal (`--emit-msl`, `f64` 제외)

  CPU SIMD와 GPU의 scale-add 및 affine map은 곱셈과 덧셈을 각각 반올림한다. 리덕션의 누적 순서는 스칼라 루프와 다를 수 있다. GPU 하강을 지원하지 않는 커널은 CPU에서 실행한다.
- **`requires`와 조합:** 배열 길이 일치 사전 조건을 선언하면 MLIR이 내부 루프 경계 검사를 제거한다.

```avocet
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
```

---

- **네이티브 Fat Binary.** `avocet build --fat <파일 또는 프로젝트>`는 CPU 프로그램과 함께 PTX, SPIR-V, 생성 가능한 MSL을 내장한다. `avocet run --fat`은 빌드 후 실행한다. 지원되는 원소별 커널의 입출력 합계가 이산 GPU에서 64 KiB, 통합 메모리에서 16 KiB 이상이면 GPU에서 실행한다. 드라이버 오류나 GPU 메모리 부족 시 CPU로 전환한다. `AVOCET_BACKEND=cpu`는 CPU 경로를 지정한다. `--strict-gpu`는 비어 있지 않은 지원 커널을 크기와 관계없이 GPU에서 시도하며, 디스패치 실패 시 종료 코드 `102`를 반환한다.

### 현재 백엔드 제한 사항

네이티브 `check`는 미지원 맵·클로저 레이아웃, 가변 캡처, 미지원 비동기 실행 구문에 `E4017`을 표시한다. 맵 값과 클로저 환경은 한 워드에 담기는 스칼라, 문자열, 스칼라·문자열 리스트, 맵과 호출 가능한 값, Python 핸들을 지원한다. 맵 순회는 네이티브 코드 생성 범위 밖이다. 컬렉션 어댑터와 인라인 `std.par` 커널은 명세에 정의된 람다 형태를 지원한다. 비동기 함수나 블록 외부의 `await`는 `E4018`이다. 코어 WebAssembly는 스칼라 함수를 내보내며 미지원 연산이 있으면 빌드에 실패한다.

`AVOCET_STRICT_ALLOC_AUDIT=1`에서 `avocet check`는 힙 값을 다루는 트리 코드 생성 본문을 진단한다. 본문에 `u64` 바인딩 또는 반환 타입이 있으면 `E4017`을, 그 밖의 경우에는 `W4019`를 표시한다. 경고가 표시된 본문은 기존 백엔드로 실행할 수 있다.

## 7. 제로 코스트 C / Python FFI

### 7.1. C FFI (`use c`)

별도의 `extern "C"` 래퍼 없이 C 헤더를 직접 임포트한다.

- C 호출은 `ffi { ... }` 블록으로 감싸며, 전달된 버퍼는 호출 기간 중 자동 Pinning(`flags.pinned = 1`)된다.
- **Null 체크 필수 (`E6022`):** C 포인터는 `ffi.Ptr<T>?`로 매핑되므로 `?` 또는 `??`로 검증해야 한다.
- **외부 뷰 탈출 금지 (`E6010`):** `ffi.View<T>`는 구조체 저장·함수 반환이 불가하며, 장기 보관 시 `.to_owned()`로 복사한다.
- **동기 콜백:** `int64_t invoke(int64_t (*callback)(void *, int64_t), void *context, int64_t value)`로 선언된 C 함수는 `ffi { c.invoke(closure, value) }` 형태로 `fn(i64) -> i64` 값을 받는다. Avocet이 컨텍스트를 제공하고 호출이 끝날 때까지 캡처한 문자열과 리스트를 고정한다. C는 호출 스레드에서 반환 전에만 콜백을 호출하며 콜백과 컨텍스트를 보관할 수 없다. Python에는 일반 변환 인자를 전달하며 Avocet 클로저의 소유권을 넘기는 경로는 제공하지 않는다.
- **리소스 해제 경고 (`W6030`):** C 리소스 생성 함수(`*_open`, `*_create`, `malloc`)는 반드시 `defer ffi { ... }`와 짝지어야 한다.
- **비동기·장기 포인터:** 호출 경계를 넘어 포인터가 유지될 때는 `let guard = ffi.pin(buf)` (`ffi.PinGuard<T>`)를 사용한다. 해제는 `defer guard.release()`로 한다 (누락 시 `W6030`).
- **Pinning 4대 규칙 (RFC-0004):** (1) 외부 호출 인자는 호출 동안 Pinning되며 `drop`은 호출 이후로 지연된다; (2) Pinning된 객체는 FBIP 재사용·제자리 해제가 금지되며, 재진입 변경 시 먼저 복사(CoW)하고 기존 버퍼는 마지막 unpin 시 해제한다; (3) `ffi.View<T>`는 2급 시민이다 (구조체 필드·반환·`Ok`/`Some` 페이로드 불가); (4) `ffi.pin` 가드는 `release()` 전까지 호출 경계를 넘어 유지된다.
- **발산 `return` 식:** 값이 필요한 위치에 `return [expr]`을 쓸 수 있다. 예: `let p = ffi { c.getenv(k.as_c_str()) } ?? return none` — `E6022` 자동 패치가 정확히 이 가드를 삽입한다.
- **헤더 투영 (Week 42):** `use c`는 함수 원형, `typedef` 체인, 정수 `#define`·열거자, `c_layout` 구조체를 읽는다. `sqlite.SQLITE_ROW` 같은 상수는 `i32` 리터럴로 치환된다. `p.field`는 `ffi.Ptr<S>`를 통해 스칼라·포인터 필드를 읽으며, 포인터 필드의 타입은 `ffi.Ptr<T>?`이다. `long`·`size_t`의 크기는 타깃 데이터 모델(LP64·LLP64·ILP32)을 따른다. 생략 가능한 C 포인터 인자에는 `none`(`NULL`)을 전달한다.
- **코드 생성·링크:** 생성되는 래퍼 없이 플랫폼 C ABI로 직접 호출한다. `ffi.Ptr<T>?`는 원시 포인터로 표현되고 `0`이 `none`이다. 문자열은 NUL로 끝나므로 `s.as_c_str()`는 복사 없이 동작하며, 리터럴은 정적 데이터를 직접 가리킨다. 기본으로 링크하는 라이브러리는 헤더 파일 이름에서 정해지며(`sqlite3.h` → `-lsqlite3`), `avocet build|run|test -l <lib> -L <dir>`로 바꿀 수 있다. 헤더 경로는 `-I <dir>` 또는 `AVOCET_C_INCLUDE_PATH`로 추가한다. 가변 인자 함수, 구조체 값 전달, Avocet 리스트를 C에 전달하는 기능은 코드 생성에서 아직 지원하지 않는다.
- **MCP:** `avocet_query_symbol("c:sqlite3.h:sqlite3_open")`은 C 원형, 투영된 Avocet 시그니처, null 가능 여부, 짝을 이루는 `defer` 해제 함수를 반환한다. `c::sqlite3.h::sqlite3_open`(`py::numpy::mean`도)도 같은 조회로 받는다.

### 7.2. Python FFI (`use py`)

CPython을 프로세스 내 C-API로 직접 호출하며, 모든 Python 예외는 `Result<T, PyError>`로 매핑된다.

- **CPU 버퍼.** `py.as_buffer(data)?`는 숫자 또는 불리언 리스트의 읽기 전용 PEP 3118 뷰를 복사 없이 제공한다. `py.as_writable_buffer(data)?`는 각 원소를 원래 타입의 크기로 연속 배치한 쓰기 가능 스냅샷을 반환한다. Python은 스냅샷을 보관하고 원본 Avocet 리스트와 독립적으로 수정할 수 있다. 두 함수의 반환 타입은 `Result<py.Object, PyError>`다. [쓰기 버퍼 예제](../examples/ffi/writable_buffer.avo)
- **DLPack 텐서.** `py.to_dlpack(data)?`는 연산 백엔드와 관계없이 숫자 리스트에서 CPU 텐서를 만든다. `py.from_dlpack(value)?`는 원래 CPU 또는 CUDA 저장소를 공유하는 일회용 객체를 반환한다. `py.dlpack_to_list(value)?`는 연속 1차원 텐서를 호스트 리스트로 복사한다. `std.tensor.Tensor<T>`는 다차원 텐서, 브로드캐스팅, 행렬곱과 명시적 CUDA 저장을 지원한다. [텐서 API](../../stdlib/std/tensor.md)
- **스레드 격리:** `py.Object`는 `task.scope`의 `spawn` 경계를 직접 넘길 수 없으며, 순수 Avocet 값 타입으로 변환하거나 `py.Shared<T>`를 사용한다.
- **스텁 타입 검사 (Week 43):** `use py "m"`은 모듈의 `.pyi` 스텁을 읽는다. 검색 순서는 소스 파일 옆, `-I` 디렉터리, `AVOCET_PY_STUB_PATH`, 호스트 인터프리터의 `sys.path`이며, 스텁을 함께 배포하는 패키지(NumPy)는 설치만 하면 된다. 오버로드, PEP 695 제네릭, 재노출(`from numpy._core.fromnumeric import mean`)을 따라간다. 모든 호출과 속성 읽기(`math.pi?`)는 `Result<T, PyError>`를 반환한다. `T`는 스텁에서 정해지고(`float` → `f64`, `int` → `i64`, `bool`, `str`, `None` → `()`, `list[float]` → `[f64]`), 스텁이 하나의 타입을 주지 않으면 문맥이 정하며(`let m: f32 = np.mean(a)?`), 그 밖에는 `py.Object`이다. 진단: `E4002`(스텁에 없는 이름), `E4003`(위치 인자 개수), `E4001`(인자 타입 불일치 또는 변환 불가). 스텁이 없는 모듈은 동적으로 호출한다.
- **값 변환:** 인자는 정적 Avocet 타입에 따라 변환된다. 숫자, `bool`, `str`, 이들의 리스트(Python 리스트로 복사), `py.Object`를 전달할 수 있다. `py.Object` 메서드: `attr(name)`, `to_f64()`, `to_f32()`, `to_i64()`, `to_bool()`, `to_str()`, `to_f64_list()`, `to_i64_list()`, `len()`이며 모두 `Result<_, PyError>`를 반환한다. `PyError`는 `type_name()`, `message()`를 제공한다. 내장 함수: `py.as_buffer(xs)`, `py.eval(src)`, `py.available()`, `py.free_threaded()`, `py.version()`.
- **런타임.** CPython은 실행 시 `AVOCET_PYTHON_LIB` 또는 `AVOCET_PYTHON` / `python3` / `python`으로 찾아 로드한다. 호출과 네이티브 객체 해제는 CPython에 스레드를 연결하고, GIL이 켜진 빌드에서는 GIL을 획득한다. `memoryview`는 열려 있는 동안 버퍼의 리스트를 고정한다. 네이티브 CFG로 하강할 수 있는 본문에는 `py.Object`와 `PyError`의 Perceus 해제를 삽입한다. 키워드 인수와 `py.Object`의 메서드 호출은 아직 지원하지 않는다.
- **MCP:** `avocet_query_symbol("py:numpy:mean")`은 스텁 오버로드와 투영된 Avocet 호출 시그니처를 반환한다.

---

## 8. 금지 패턴 (LLM 할루시네이션 방지 체크리스트)

| 금지 패턴 (타 언어 습관) | 올바른 Avocet 문법 | 에러 / 비고 |
| :--- | :--- | :--- |
| `fn f<'a>(x: &'a str)` | `fn f(x: str)` | 라이프타임·`&` 문법 없음 |
| `std::fs::read(...)` / `Unit::Kelvin` | `std.fs.read(...)` / `Unit.Kelvin` | `::` 사용 금지 |
| `if a && !b \|\| c` | `if a and not b or c` | 단어 논리 연산자만 허용 |
| `let x = null` / `None` | `let x: str? = none` | 소문자 `none`만 허용 |
| `try { ... } catch (e) { ... }` | `match res { Ok(v) => ... Err(e) => ... }` | 예외 구문 없음 |
| `let x = 10;` | `let x = 10` | 세미콜론 금지 |
| `class Child extends Base` | `struct` + `trait` + `impl` | 상속 없음, 조합만 허용 |
| `let f: f64 = int_val` | `let f: f64 = f64(int_val)` | 암묵적 형변환 금지 |
| `return ffi.c_str_view(p)` | `return ffi.c_str_view(p).to_owned()` | `E6010` 뷰 탈출 금지 |
| 정수 두 값의 나눗셈으로 실수 비율 계산 | `f64(a) / f64(b)` | 나눈 뒤 형변환하면 이미 소수부가 잘린다 |
| 불변 매개변수에 대입 | `let mut local = input`으로 지역 값을 만든 뒤 변경 | `E2042`. `mut` 매개변수로 바꾸면 호출자의 값이 변경된다 |
| `T?` 또는 `Result<T, E>`를 `T`로 사용 | 요구사항에 맞는 기본값을 `??`로 지정하거나 반환 타입이 허용할 때 `?`로 전파 | `E4001`. 패치에 제시된 기본값은 검토가 필요한 예시 |
| `std.par.map(xs, \|x\| "{x}")` | 순수 스칼라 연산만 유지 | `E5010` 커널 내 동적 RC 금지 |
| `", ".join(xs)` / `xs.sort()` / `s.length()` | `xs.join(", ")` / `xs.sorted()` / `s.len` | `E4008` (안전한 경우 이름 변경 패치) |
| `map`/`filter` 클로저 안의 `return` / `?` | `for` 루프 사용 | `E4015` 클로저 제어 흐름 |
| 에러 회피용 `requires`/`invariant` 삭제 | 호출부에 가드 추가 또는 로직 수정 | `W9001` 계약 약화 금지 |

---

## 9. AI 에이전트 MCP 실행 프로토콜

`avocet spec`은 네트워크 연결이나 MCP 세션 없이 내장 `avocet://spec/compact` 리소스와 동일한 본문을 표준 출력에 쓴다.

1. **추측 전 조회:** 외부 모듈·C 헤더(`"c:header.h:fn"`)·Python 모듈(`"py:mod:fn"`) 호출 전 `avocet_query_symbol`로 정확한 시그니처와 `requires` 계약을 확인한다.
2. **가상 검증 우선:** 디스크 저장 전 `avocet_check(files, include_patches=true)`로 컴파일·Aliasing(`E2xxx`)·계약(`E3xxx`)을 검증한다.
3. **결정적 패치 적용:** 최신 진단의 `safe_auto_apply: true` 패치부터 검토한다. 요구 동작을 보존하는 경우 `avocet_apply_patch`에 `<diagnostic.id>:<patch.patch_id>`를 전달한다. `review_unsupported_operation` 패치는 수동 검토용 안내를 담는다. 공개 시그니처, 기본값, 산술 동작을 바꾸는 편집은 요구사항과 대조한다.
4. **에스컬레이션 규칙:** 동일 `(file, code, line)` 에러가 2회 연속 발생하거나 `escalation_recommended: true`가 반환되면 임의 수정을 멈추고 사용자에게 구조화된 선택지를 묻는다.
5. **테스트 통과 후 저장:** `avocet_run_tests`로 관련 인라인 테스트 및 `ensures` 사후 조건 통과를 확인한 뒤 최종 반영한다.
