# Avocet 구현 미흡 사항 점검 및 보완 계획 (Remediation Plan)

- 작성일: 2026-12-08
- 기준 커밋: `4989e54` (Week 50 완료 시점, `main`)
- 대상: Week 1 ~ Week 50 (`v0.1.0-alpha.1` ~ `v0.1.0-rc.1` 진행분)
- 관련 문서: [`milestone.md`](milestone.md), [`../CHANGELOG.md`](../CHANGELOG.md), [`spec/avocet-spec.md`](spec/avocet-spec.md)

---

## 1. 목적과 점검 방법

`milestone.md`의 주차별 완료 기준(Exit Criteria)과 릴리스 게이트를 실제 구현과 대조했다. 대조 대상은 `CHANGELOG.md`와 릴리스 보고서에서 "완료"로 기록한 항목이다. 이 문서는 그 결과와, 다음 주차(Week 51)로 넘어가기 전후에 수행할 보완 계획을 정리한다.

점검 방법:

1. 릴리스 묶음 5개 구간(Week 1–12, 13–22, 23–32, 33–40, 41–50)을 나누어, 구간별로 마일스톤·CHANGELOG·스펙의 주장을 코드와 대조했다.
2. 주장마다 `target/debug/avocet.exe`로 탐침(probe) 프로그램을 만들어 `check` / `test` / `run` / `build --release` / `--target=wasm32-wasip2` 등으로 **실제 실행**해 확인했다. 메모리는 빌드된 실행 파일의 최대 작업 집합(peak working set)으로 측정했다.
3. 심각도 High 항목은 코드 위치를 다시 읽거나 재현해 교차 확인했다. 교차 확인 예: `jit.rs:2059`의 유일한 `drop` 호출, `main.rs:1494-1546`의 Release 경로, `simd.rs:116`의 FMA 기본값, `fmt`의 주석 삭제, 0으로 나누기 크래시.

점검 환경: Windows 11, RTX 3080 Ti(CUDA/Vulkan 드라이버 있음), `clang`/`llc`/`mlir-opt` 없음. Linux·macOS 고유 동작과 Metal은 이 환경에서 직접 확인하지 못했다.

---

## 2. 요약

**핵심 결론: 많은 항목이 "`check`는 통과하지만 컴파일된 프로그램에서는 동작하지 않는" 상태다.**

- 분석 단계(HIR/MIR/MLIR 텍스트)는 대부분 구현되어 있다.
- 그러나 분석 결과가 Cranelift 코드 생성까지 이어지지 않은 영역이 여럿이다. 테스트도 대부분 분석 단계의 출력(MIR 덤프, MLIR 텍스트, 런타임 단위 테스트)만 검증해서 이 공백이 드러나지 않았다.

가장 심각한 문제 5가지:

| # | 문제 | 영향 |
| :--- | :--- | :--- |
| 1 | **컴파일된 코드가 힙 메모리를 해제하지 않음** (Perceus `drop`이 FBIP 전용 경로에서만 생성됨) | 100만 회 루프 예제에서 924 MB 사용. "누수 0건" 게이트는 테스트 하네스가 남은 할당을 회수해서 생긴 결과였음 |
| 2 | **`build --release`가 MLIR→LLVM `-O3`를 거치지 않음** (LLVM IR은 통계만 남기고 버리고, 바이너리는 Debug와 같은 Cranelift로 생성) | Phase 2의 성능 주장, MLIR SIMD 벡터화, `noalias` 최적화가 실제 바이너리에 반영되지 않음 |
| 3 | **`async`/`await`/`task.scope`를 실행할 수 없음** (MIR 상태 머신은 설명용이고, 런타임에 spawn/await ABI가 없음) | Week 52 `std.net`/`std.http`, Week 53 `std.db`의 전제 조건 미충족 |
| 4 | **WASM 백엔드가 숫자 연산 부분집합만 지원** (WASI import 없음, 리스트·enum은 메모리 범위 오류, 미지원 연산은 0으로 대체, 컴포넌트에 export 없음) | Week 38/39/50의 WASI 목표와 Week 59의 WASM 빌드 게이트 미충족 |
| 5 | **조용히 틀린 결과를 내거나 크래시하는 기본 기능** (`for (a, b) in xs`가 0을 반환, 0으로 나누기·`for c in "abc"`가 프로세스 크래시, `invariant`를 런타임에 검사하지 않음, `fmt`가 주석 삭제) | 사용자 코드의 정확성과 데이터 손실 문제 |

발견 항목 수(중복 제거 후):

| 심각도 | 건수 | 비고 |
| :--- | :---: | :--- |
| High | 18 | 정확성·메모리·핵심 경로 미구현 |
| Medium | 21 | 기능 부분 구현, CI에서 건너뛰는 테스트 |
| Low | 13 | 진단 품질, 작은 사양 차이 |
| 문서 정정 | 9 | 사실과 다른 보고·스펙 문구 (3장, DOC-1~9) |

2026-12-09 추가 발견: High 2건(MEM-7, MEM-8), Medium 4건(LANG-15, LANG-16, REL-5, FFI-4), Low 1건(CI-6). 이 중 MEM-7은 해결했고, LANG-15는 Week 51, LANG-16은 Week 52에 해결했다.

2026-12-10 추가 발견: Medium 1건(CI-7). sccache 설정 때문에 Build, Lint & Test를 제외한 CI 잡은 그동안 실행되지 않았다. 처음 실행된 잡에서 CI-7이 드러났다.

---

## 3. 사실과 다른 보고 및 문서 (즉시 정정 대상)

코드 수정과 별개로, 이미 공개된 문서 가운데 사실과 다른 주장이 있다. 신뢰성 문제이므로 다른 수정보다 먼저 정정한다(DOC 항목, 모두 규모 S).

| ID | 위치 | 현재 주장 | 실제 | 정정 방향 |
| :--- | :--- | :--- | :--- | :--- |
| DOC-1 | `docs/reports/phase2-v0.1.0-beta.1.md:8,16`, CHANGELOG beta.1 요약 | Release 바이너리가 MLIR→LLVM `-O3` 경로로 생성됨 | Cranelift가 생성. LLVM IR은 검증·통계용 | "MLIR 분석 + LLVM IR 방출(실험)"으로 정정 |
| DOC-2 | `docs/reports/phase2-v0.1.0-beta.1.md:18,60-62`, `CHANGELOG.md` (beta.1 절) | CPU 벤치마크 C `-O3` 대비 92.5%/112.8%/128.3% PASS | `tests/benchmarks/phase2_cpu_report.md` 기준 4개 중 3개가 71~75% | 같은 조건으로 재측정한 뒤 수치를 하나로 통일하고 미달은 미달로 표기 |
| DOC-3 | AI 자가 치유 벤치마크 보고(96.7%) | 주요 LLM 자가 치유율 | LLM 호출 없음. 컴파일러 자동 패치와 고정 정답 소스만 사용하고, 루프 횟수를 2로 상한 고정(`ai_self_healing_bench_30.rs:99`) | "결정적 자동 패치 적용률"로 명칭 변경 |
| DOC-4 | CHANGELOG alpha.3 | ASAN/LSAN 메모리 누수 0건 | JIT 테스트마다 `JitAllocScope`가 남은 할당을 회수(`alloc.rs:225-262`)하고, `reclaimed_on_teardown`은 검사하지 않음 | "런타임 단위 테스트 기준"으로 한정하고 MEM-1 해결 후 재측정 |
| DOC-5 | `docs/spec/avocet-spec.md:205` | GPU 결과가 CPU와 비트 단위로 동일(FMA 융합 없음) | 기본 CPU 경로가 FMA 융합 커널 사용(`simd.rs:116,174`). 같은 입력에서 CPU 8, GPU 7 | GPU-1 수정으로 해결하고 회귀 테스트 추가 |
| DOC-6 | Week 38 보고, CHANGELOG beta.2 | WASM Component + Node/Python 무래퍼 호출 | 컴포넌트에 core instance·canon lift·export 섹션이 없음(`wasm_emit.rs:276-290`). 호스트는 core 모듈을 로드하고, 스칼라 함수만 동작 | 지원 범위를 "스칼라 함수 core 모듈"로 명시 |
| DOC-7 | `docs/reports/simd_report.md` | MLIR `vector` 자동 벡터화 성능 | 측정값은 직접 작성한 Rust SIMD 커널(`runtime/avocet-rt/src/simd.rs`)의 성능 | 측정 대상 명시 |
| DOC-8 | CHANGELOG beta.1 | 증분 빌드 2.67 ms | 벤치마크 문서는 8.22 ms이고, CLI는 증분 캐시를 사용하지 않음 | 수치 통일, "라이브러리 수준"으로 한정 |
| DOC-9 | Week 27 스펙·CHANGELOG | `melior` + `llvm-sys` 연동 | 의존성 없음. `mlir`/`mlir-sys` 피처는 빈 피처 | 현재 구조(텍스트 방출 + 외부 `mlir-opt` 검증)로 정정하거나 REL-3 수행 |

---

## 4. 영역별 미흡 사항

표기: 심각도 H/M/L, 규모 S(≤2일)/M(3~5일)/L(1~2주). "원 주차"는 해당 기능이 계획되었던 주차다.

### 4.1 메모리 관리 (Perceus / 런타임)

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| MEM-1 | W18, W21 | **H** | 일반 코드 생성 경로(`compile_user_fn`)가 MIR의 `drop`/`dup`을 무시한다. `rt.drop` 호출은 FBIP CFG 경로(`jit.rs:2059`)에만 있고, AOT도 같은 코드를 쓴다. 측정 결과: 문자열 필드 구조체 + 32원소 리스트 100만 회 루프에서 924 MB(`--release`도 919 MB) | 모든 함수에서 CFG MIR의 `Drop`/`Dup`을 생성(타입별 `avocet_drop`/`list_drop`/`str_drop`/`tagged_drop`) | L |
| MEM-2 | W18 | **H** (잠재) | 생존 분석이 메서드 호출의 receiver를 사용으로 세지 않아 `drop(s)`가 `s.contains(..)`보다 먼저 배치된다(`perceus.rs:686`). MEM-1을 고치면 바로 use-after-free가 된다 | `collect_rvalue_uses`에서 callee/receiver를 사용으로 집계. **MEM-1보다 먼저 수정** | S |
| MEM-3 | W22 | **H** | 누수 감사가 누수를 가린다. `reclaimed_on_teardown > 0`을 검사하지 않고(`jit.rs:768,1062`), ASAN/LSAN CI는 Rust 테스트만 돌리며 컴파일된 `.avo` 바이너리는 실행하지 않는다 | `reclaimed_on_teardown > 0`이면 실패 처리. UI 바이너리를 ASAN으로 실행하는 CI 잡 추가 | M |
| MEM-4 | W20 | M | MIR가 `stack` 표시한 구조체도 코드 생성에서는 항상 `rt.alloc`을 호출한다(`jit.rs:4088`). `StackStructInit`/`StackListInit`을 처리하지 않고, 작은 리스트 리터럴은 MIR에서도 승격되지 않는다 | 스택 슬롯으로 생성. `escape.rs`의 소형 리스트 조건 점검 | M |
| MEM-5 | W20 | M | 지연 해제(`avocet_drop_deferred`)는 export만 되어 있고 호출하는 곳이 없다. 100만 노드 리스트 5회 생성 시 311 MB이며, 해제하지 않으니 스택 오버플로도 없을 뿐이다 | MEM-1 이후 재귀 해제를 지연 큐로 연결 | M |
| MEM-6 | W19 | M | 계약(`requires` 등)이 있는 함수는 FBIP 경로에서 제외되어 재사용이 사라진다(`jit.rs:1464,1837`). 같은 예제가 5.4 MB에서 35.7 MB로 증가 | 일반 경로에서 `DropReuse`/`AllocAt`/`SwitchReuse` 생성(MEM-1과 같은 작업) | M |
| MEM-7 | W18, W20 | **H** | 가변 값 의미론이 깨져 있었다. 대입은 객체를 공유하는데, 필드·원소 대입과 `push`·풀 갱신이 공유된 객체를 그대로 고쳤다. `let b = a; a.x = 2` 뒤 `b.x`가 2가 되고, `a.next = Some(a)`는 자기 자신을 가리키는 포인터 순환을 만들었다(깊이 상한 10까지 순회). 순환이 생기면 참조 계수로 회수할 수 없다. JIT, AOT, `--release`, WebAssembly 모두 같았다 | 제자리 갱신 전에 공유된 객체를 복사(copy-on-write). 단독 소유면 복사하지 않아 Perceus/FBIP의 제자리 갱신을 유지 | M |
| MEM-8 | W18, W21 | **H** | 트리 MIR 경로는 참조를 세지 않으므로, 네이티브 Perceus 경로가 받지 않는 형태를 쓰는 함수는 힙 값을 회수하지 않는다(MEM-1은 네이티브 경로가 받는 형태에 한한다). 2026-12-09에 확인한 형태: 중첩 필드 대입(`o.inner.x = 5`), 원소의 필드 대입(`xs[0].x = 7`), 문자열 리터럴의 필드 대입(`a.name = "z"`), 튜플·열거형 페이로드의 갱신, `while` 안의 `match`로 옵셔널 사슬 순회, 레코드 기본값을 쓰는 `??`, 옵셔널 레코드 필드를 담는 FBIP 재사용(`a = Node { next: Some(a) }`), 리스트의 리스트에 `push`. Week 51에 확인한 형태: 제네릭 구조체(`Box<T>`), 중첩 튜플, 문자열 리터럴의 튜플 원소 대입(`t.1 = "b"`). Week 52에 확인한 형태: 힙 필드가 있는 레코드의 메서드(`s.mean()`), 힙 필드가 있는 레코드를 받아 스칼라를 돌려주는 함수(`fn mean(s: Summary) -> i64`), 레코드 페이로드가 있는 열거형(`Dot(Point)`)의 `match`. [값 독립성 픽스처](../tests/ui/pass/mvs_value_independence.avo)는 이 때문에 엄격 검사를 통과하지 못한다 | 위 형태를 네이티브 경로로 생성해, 힙 값을 다루는 본문이 트리 경로에 남지 않게 한다. 그 뒤 `tests/ui/pass` 전체에 엄격 검사를 적용하고, 예외는 목록으로 관리 | M–L |

### 4.2 언어 기능 정확성

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| LANG-1 | W10 | **H** | `for (a, b) in xs`가 `check`를 통과한 뒤 a, b가 항상 0으로 실행된다. 이름 하나짜리 패턴만 처리하고 나머지는 조용히 버린다(`jit.rs` 약 3905행) | `for` 패턴 전체를 생성하거나 진단으로 거부. `aot.rs`도 점검 | S |
| LANG-2 | W3 | **H** | 정수를 0으로 나누면 진단 없이 프로세스가 죽는다(재현: exit 132 Illegal instruction, 환경에 따라 stack overflow·exit 139) | 나눗셈·나머지 앞에 0 검사 trap(계약 위반과 같은 형식의 런타임 오류) | S |
| LANG-3 | W10 | **H** | `for c in "abc"`가 HIR에서 허용된 뒤 JIT가 문자열을 리스트로 취급해 크래시한다 | 문자열 순회 구현(`chars()`와 동일 의미)이나 E-코드로 거부 | S |
| LANG-4 | W7, W15 | **H** | 구조체 `invariant`를 런타임에 검사하지 않는다. MIR에는 `check_invariant`가 있지만 코드가 생성되지 않는다. `Temperature{-300}` 생성과 변경 모두 통과한다. 스펙 53행은 생성·변경 시 검사를 약속한다 | `CheckInvariant`를 `requires`와 같은 방식으로 생성(JIT·AOT) | S–M |
| LANG-5 | W8 | **H** | 같은 프로젝트 안의 다중 파일 모듈이 동작하지 않는다. CLI 단일 파일에서 형제 모듈 `use`가 E4002이고, 저장소 자체의 `tests/ui/modules/main_ok.avo`도 `check`에서 실패한다. 해석되지 않는 `use`는 오류 없이 통과하고, MCP `run_tests`는 cross-module call 오류를 낸다 | CLI·코드 생성에서 형제 `.avo` 모듈 해석. 해석 불가 `use`는 E4002 | M–L |
| LANG-6 | W8 | **H** | 제네릭 enum을 쓸 수 없다. `Maybe.Just(5)`의 타입이 `Maybe<i64>`가 아니라 `Maybe`로 추론되어 match에서 E4001이 난다 | 베리언트 생성자·패턴에서 제네릭 인스턴스화 | M |
| LANG-7 | W5 | M | 크기 지정 정수를 검사·절단하지 않는다. `let b: u8 = 250 + 10`이 260이 되고, `let z: u8 = 300`이 허용된다 | 리터럴 범위 검사, 선언 폭으로 절단 또는 trap | M |
| LANG-8 | W7, W9 | M | 기본 매개변수 값이 `check`를 통과한 뒤 `run`에서 "Verifier errors"가 난다 | 코드 생성 전에 호출 지점에서 기본값 채우기 | S |
| LANG-9 | W9, W49 | M | 맵 `{K: V}`와 클로저 값이 `check`를 통과한 뒤 `run`에서 내부 디버그 덤프 오류가 난다(`unsupported MIR expression ... MapLit(...)`) | 1단계: `check`에서 정식 E-코드 진단. 2단계: 맵·클로저 값 코드 생성 | S / L |
| LANG-10 | 공통 | M | 테스트 하나에 미지원 구문이 있으면 파일 전체의 `avocet test`가 exit 2로 끝나고 다른 테스트도 실행되지 않는다 | 테스트 단위로 컴파일하고 실패는 진단으로 보고 | M |
| LANG-11 | W9 | L | `let` 문법은 패턴을 허용(EBNF)하지만, 구현은 이름만 받는다(`let Some(x) = …`는 E1020) | 구현하거나 EBNF를 축소 | S–M |
| LANG-12 | W8 | L | 구조체 리터럴의 명시적 제네릭 인자 `Box<str> { … }`가 비교식으로 파싱된다. EBNF에 `StructLit` 정의가 없다 | EBNF 정의 및 파서 처리 | S |
| LANG-13 | W14 | L | 중첩 패턴의 완전성 힌트가 부정확하다(`Some(_)` 대신 `Some(Ev.Key(_))`가 맞음) | 중첩 생성자 기반 반례 생성 | S |
| LANG-14 | W25 | L | 비동기가 아닌 함수 안의 `await`가 `check`를 통과한다 | E-코드 진단 추가 | S |
| LANG-15 | W10 | M | 튜플 원소 대입(`t.0 = 5`)이 `check`를 통과한 뒤 JIT에서 내부 오류(`unknown field '(i64, i64).0' in JIT assign`)로 실패한다. 6.1의 "check 통과 = 실행 가능" 원칙 위반 | 튜플 원소 대입 코드 생성(두 경로, copy-on-write 포함) | S |
| LANG-16 | W8 | M | 다른 모듈(패키지)의 레코드 필드를 읽는 프로그램이 `unknown field 'geo.Acc.hits'`로 컴파일되지 않는다. 그래서 모듈 간 FBIP 재사용(MEM-6의 마지막 항목)도 막혀 있다 | 모듈 경로가 붙은 레코드 이름을 필드 조회와 코드 생성에서 해석 | M |

### 4.3 도구 (fmt / 증분 / 패키지)

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| TOOL-1 | W11 | **H** | `avocet fmt`가 모든 주석을 삭제한다(재현 확인). 렉서가 주석을 버리고(`avocet-lexer/src/lib.rs:98`) 포매터는 AST만 출력한다. 제자리 포맷은 사용자 코드 손실로 이어진다 | 렉서에서 주석을 trivia로 보존해 AST에 부착하고 주석 포함 fmt 테스트 추가. **수정 전까지 주석이 있는 파일은 `fmt`가 거부하도록 임시 가드** | M |
| TOOL-2 | W24 | M | salsa 증분 캐시가 CLI에 연결되지 않아 모든 `build`가 처음부터 빌드한다. `IncrementalProject`는 테스트에서만 쓰인다 | `target/` 아래 캐시 영속화나 watch/daemon 모드로 `build`/`run`에 연결 | M |
| TOOL-3 | W30 | L | `Avocet.lock`에 경로 의존성이 절대 경로로 기록되어 버전 관리에 넣을 수 없다 | 워크스페이스 루트 기준 상대 경로로 기록 | S |
| TOOL-4 | W35 | L | LSP 통합 테스트가 4개뿐이다. 기능 자체는 탐침에서 모두 동작했다 | 기능별 테스트 추가 | S |
| TOOL-5 | W33 | L | MCP `avocet_query_symbol`이 `c::` 표기를 찾지 못하고 `c:`만 받는다 | 두 표기 모두 허용 | S |

### 4.4 동시성 (async / task.scope)

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| CONC-1 | W25 | **H** | `await`, `task.scope`, `task.*` 호출이 실행되지 않는다. `'await' is not yet supported in sync JIT`(`jit.rs:4328`), `unresolved cross-module call 'task.scope'`. 파일 안 어디에든 `task.*` 호출이 있으면 파일 전체 실행이 실패한다 | 코루틴 프레임과 poll 코드 생성, `task.*` intrinsic 하강 | L |
| CONC-2 | W25 | **H** | 런타임 `task.rs`는 스케줄러가 아니라 spawn마다 OS 스레드를 쓰는 Rust API다. C ABI에는 scope enter/cancel/sleep/exit만 있고 spawn/await/join이 없다 | `avocet_task_spawn`/`await`/`join` C ABI. 스케줄러 결정(스레드 풀 + 협력적 취소) | M–L |
| CONC-3 | W26 | M | 원자적 RC 승격(`PromoteAtomic`)은 생성되지만 `s.spawn`이 컴파일되지 않아 실제로는 한 번도 실행되지 않는다. TSAN CI는 Rust 런타임 테스트만 대상이다 | CONC-1 이후 `.avo` spawn 스트레스 테스트를 TSAN으로 실행 | M |
| CONC-4 | W50 | M | `std.fs` 비동기 I/O가 없다(CONC-1에 의존) | CONC-1 이후 `fs.read_text_async` 등 추가 | M |

### 4.5 Release 파이프라인 (MLIR / LLVM / SIMD)

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| REL-1 | W29, W37 | **H** | `build --release`가 LLVM IR을 만든 뒤 버리고 Cranelift로 바이너리를 생성한다(`main.rs:1508-1518`). Debug와 Release 오브젝트 크기가 같다. 방출된 `.ll`은 `print`와 런타임 선언이 빠져 그대로는 링크할 수 없다 | `.ll`에 런타임 호출·선언 하강, `clang -O3`로 오브젝트 생성·링크. 도구가 없으면 Cranelift로 폴백하고 경고. Debug/Release 출력 일치 E2E 테스트 | L |
| REL-2 | W31 | **H** | CPU 벤치마크 목표(C 대비 90~100%) 미달: `sort_bench` 74.8%, `tree_update` 73.8%, `parser_scan` 71.4% | REL-1·MEM-1 이후 재측정. 그때도 미달이면 튜닝 과제로 분리 | S (측정) / L (달성) |
| REL-3 | W27 | M | `melior`/`llvm-sys` 미연동. `sys_bridge.rs`가 손으로 선언한 `extern "C"` 7개뿐이고 `build.rs`도 링크 지시도 없어 `--features mlir-sys`는 링크에 실패한다 | `mlir-sys` 피처에 실제 의존성 + 시스템 LLVM 탐색 `build.rs`, 아니면 사양을 텍스트 방출 구조로 변경(DOC-9) | M |
| REL-4 | W28 | M | MLIR 경계 검사 제거가 `while` 루프에서 동작하지 않는다(`sort_bench` `bce=0/15`) | `scf.while`까지 assume 범위 전파 확장 | M |
| REL-5 | MEM-7 | M | MVS copy-on-write는 필드·원소 갱신마다 헤더 검사(분기 1회)를 추가한다. 정렬처럼 원소를 반복 갱신하는 루프에서의 비용을 아직 측정하지 않았다. 단, 캐시된 리스트 매개변수는 진입 시 한 번만 검사한다 | REL-2 재측정에 포함. 비용이 있으면 루프 안의 반복 검사를 첫 검사 이후 단독 소유로 보는 분석으로 제거 | S (측정) / M |

### 4.6 WebAssembly / WASI

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| WASM-1 | W38 | **H** | 모듈의 import가 비어 있다. `print`가 아무것도 출력하지 않고, 리스트 `push`/`len`·enum 페이로드 match·`std.par`가 `memory access out of bounds`로 실패한다 | WASI preview2 import(`fd_write`, clock, fs)와 리스트·문자열·enum 런타임을 WASM으로 하강 | L |
| WASM-2 | W38 | **H** | 생성기가 모르는 호출·내장 함수를 0으로, 기타 연산은 조용히 생략한다(`wasm_emit.rs:986-990,1129-1137`). Week 50에 `std.fs/path/time`만 막았다 | 미지원 연산은 모두 컴파일 오류(지원 목록 방식으로 전환) | S |
| WASM-3 | W38 | **H** | 컴포넌트가 정식 Component Model이 아니고(export 없음), WIT 시그니처가 core ABI와 맞지 않는다(`list<f32>` 인자 3개 대 ptr/len 5개 필요) | canonical ABI lift/lower 생성, 또는 당분간 스칼라 시그니처만 WIT export | M–L |
| WASM-4 | W50 | M | `std.fs`/`std.path`/`std.time`을 WASI에서 쓸 수 없다(현재는 빌드 거부) | WASM-1 이후 WASI fs/clock으로 구현하고 Week 50 테스트를 WASI에서 실행 | M |
| WASM-5 | W38 | L | CI에서 Python wasmtime 설치 실패를 무시(`… \|\| true`)해 테스트를 건너뛴다 | 설치 실패를 잡 실패로 처리 | S |

### 4.7 GPU / HAL

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| GPU-1 | W44 | **H** | 기본 CPU SIMD 경로는 FMA 융합 커널을 쓰고 `--fat`/CUDA/Vulkan 경로는 비융합이라, 같은 프로그램이 경로에 따라 8 또는 7을 출력한다 | 기본 하강에서 `<false>`(비융합) 커널 사용, 해당 입력으로 회귀 테스트 | S |
| GPU-2 | W44 | M | GPU 커널 부분집합이 작다. `if`·형변환·헬퍼 호출이 있는 커널과 `reduce`는 GPU로 가지 않는다 | `select`, 형변환, 트리 리덕션 하강 | M–L |
| GPU-3 | W45, W46 | M | GPU 디스패치는 `--fat`일 때만 일어난다. 연속 커널 사이에 데이터가 장치에 남지 않고 매번 다시 업로드된다(W5011) | 한 함수 안 연속 `par` 호출에서 `HalBuffer` 장치 상주 유지 | M |
| GPU-4 | W44 | M | PTX/SPIR-V를 MLIR/LLVM이 아닌 직접 작성 방출기로 만든다(`gpu_nvptx.rs:120`, `gpu_spirv.rs:240`). 동작은 확인됨(CUDA 드라이버 JIT, Vulkan 실행) | 의도된 설계 변경으로 문서화하고, MLIR 경로는 REL-3와 함께 재평가 | S (문서) |
| GPU-5 | W47 | M | DLPack이 소비자 장치를 확인하지 않고 CUDA를 고른다. CPU 전용 torch에서 `avocet test torch_dlpack.avo`가 실패한다. CUDA torch와 JAX는 한 번도 테스트하지 않았다 | `__dlpack_device__` 협상과 `kDLCPU` 폴백, CUDA torch 잡 | M |

### 4.8 FFI

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| FFI-1 | W42 | M | C 헤더 스캐너가 `#include`를 무시한다(`cheader.rs:455-457`). 여러 파일로 나뉜 헤더(curl, zlib 등)의 상수·타입을 찾지 못하고, 해석 못 한 타입은 `Unknown`으로 검사하지 않는다 | `-I` 기준 include 재귀 해석(깊이 제한) | M |
| FFI-2 | W41 | L | 재진입 콜백 CoW 규칙에 E2E 테스트가 없다(클로저 값을 C 콜백으로 넘길 수 없음) | LANG-9 2단계 이후 E2E 추가 | M |
| FFI-3 | W43 | L | PEP 3118 버퍼가 읽기 전용이다. free-threaded 3.13t는 검증하지 않았다 | 쓰기 가능 버퍼 옵션, 3.13t CI | M |
| FFI-4 | W43 | M | `py.Object` 핸들을 프로그램 종료 전까지 해제하지 않는다(스펙 7.2의 알려진 한계). 또 클로저 값과 콜백(LANG-9 2단계, FFI-2)이 생기면, Python 객체가 Avocet 콜백을 붙잡고 그 콜백이 다시 `py.Object`를 붙잡는 언어 간 순환이 가능해진다. 이 순환은 어느 쪽의 참조 카운트로도 회수되지 않는다 | `py.Object`를 Perceus가 해제(`Py_DecRef`)하고, 콜백 핸들의 소유 규칙(명시적 해제 또는 약한 핸들)을 스펙에 정한 뒤 E2E 추가 | M |

### 4.9 테스트 / CI / 벤치마크 신뢰성

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| CI-1 | W42–47 | M | FFI·GPU E2E 테스트가 일반 CI에서 건너뛰어진다. numpy·torch·sqlite 헤더를 설치하지 않고 `AVOCET_TEST_GPU`를 설정하지 않으며, 건너뛸 때 `eprintln`만 남긴다 | 의존성을 갖춘 Linux 잡, Vulkan lavapipe 야간 잡. 건너뛴 테스트 수를 집계해 보고 | S–M |
| CI-2 | W39 | M | 교차 컴파일 테스트가 링크에 실패하면 QEMU 실행을 조용히 건너뛰고 통과한다(`cross_compile_4targets_e2e.rs:226,288`) | 교차 툴체인이 있으면 링크 성공을 필수로 | S |
| CI-3 | W36, W56 | M | 자가 치유 벤치마크에 LLM이 없다(DOC-3) | Week 56에서 실제 LLM(녹화 또는 실시간) 하네스, 루프 상한 제거 | M |
| CI-4 | W5 | L | Python 프로토타입 대조가 8건이고 코드·심각도만 비교한다(span·메시지·패치는 비교하지 않음) | E1010–E1013 사례와 edit 비교 추가 | S |
| CI-5 | W12 | L | "UI 스냅샷 100건" 게이트가 모호하다(alpha.2 당시 `.avo` 105개, `.snap` 56개) | 게이트 문구 명확화 | S |
| CI-6 | R2 | L | CI의 ASAN 루프가 작업 공간 탐침(`remediation_r2_modules`)을 포함하지 않는다. 그 루프는 `--emit-obj`로 객체 하나만 만들어 링크하는데, 작업 공간 빌드는 진입 모듈 객체만 내기 때문이다. 이 탐침은 최대 메모리만 검사한다 | 작업 공간의 모든 모듈 객체를 내보내거나 ASAN 런타임으로 직접 링크 | S |
| CI-7 | W60 | M | CI의 ASAN 잡이 Cranelift `aot_build_tests`·`ui_jit_tests`를 제외한다. AOT 테스트는 sanitizer로 빌드한 런타임을 일반 rustc로 링크하지 못한다. cranelift-jit 0.116은 ASAN 메모리 배치에서 X86PCRel4 재배치가 넘친다(`compiled_blob.rs:58`) | Cranelift 업그레이드 또는 JIT 코드·데이터를 2 GiB 안에 배치. AOT 테스트는 ASAN 런타임으로 링크 | M |

### 4.10 표준 라이브러리 소스

| ID | 원 주차 | 심각도 | 내용 및 근거 | 수정 방향 | 규모 |
| :--- | :---: | :---: | :--- | :--- | :---: |
| STD-1 | W49, W50 | L | `stdlib/std`에 `core`/`collections`/`fs`/`path`/`time`의 `.avo` 소스가 없다(HIR 내장 + 런타임). Week 57 `avocet doc`의 입력이 없다 | 시그니처·계약·예제를 담은 선언 전용 `.avo` 작성 | M |

---

## 5. 정상 동작이 확인된 항목

보완 범위를 좁히기 위해, 실제 실행으로 확인된 항목을 함께 기록한다.

- **프론트엔드**:
  - 구조체 기본값, 트레이트/impl, 트레이트 바운드, 제네릭 구조체·함수 단형화, enum(단위·튜플·구조체 베리언트), 중첩 패턴, `?`/`??`, match 가드, `defer` LIFO(`?` 조기 반환 포함)가 모두 동작했다.
  - 금지 패턴 E1010–E1013과 자동 패치, 구문 오류 30종 무패닉 복구가 확인됐다.
  - `fmt` 멱등성(주석 제외), proptest 10만 건 CI도 확인됐다.
- **계약**: `requires`/`ensures`/`old()`/`assert` 런타임 검사(E3012/E3013/E3099)가 동작했다.
- **FBIP**: 계약이 없는 표준 `increment_head`는 AOT에서 실제로 메모리를 재사용했다(100만 회, 5.4 MB).
- **AOT/패키지**:
  - Cranelift AOT 독립 실행 파일이 생성됐다.
  - `docs/examples/packages` 경로 의존성 빌드·실행·테스트가 동작했다.
  - 5개 타깃 릴리스 워크플로가 있다.
  - aarch64/riscv64 ELF 오브젝트가 생성됐다.
- **MCP/LSP**:
  - `avocet_check`/`apply_patch`/`run_tests`/`query_symbol`/`profile_hal`, 리소스, 가드레일(W9001), Streamable HTTP가 동작했다.
  - LSP 진단·hover·정의 이동·자동완성·CodeLens가 동작했다.
- **FFI**: `use c` sqlite3 예제와 `use py` CPython 프로세스 내 호출이 동작했고, numpy 제로 카피와 PyTorch CPU DLPack 왕복도 확인됐다.
- **GPU**: 실제 CUDA(`cuLaunchKernel`)와 Vulkan 실행, 64KB 기준 자동 라우팅, CPU 폴백, `--strict-gpu`가 동작했다.
- **Week 49–50 표준 라이브러리**: core/collections/arena/fs/path/time이 JIT·AOT에서 동작했다.

---

## 6. 보완 계획

### 6.1 원칙

1. **틀린 결과가 가장 먼저다.** 조용히 틀린 값을 내거나, 크래시하거나, 데이터를 잃는 결함을 기능 추가보다 먼저 고친다.
2. **"check 통과 = 실행 가능"을 보장한다.** 코드 생성이 지원하지 않는 구문은 `check` 단계에서 정식 E-코드로 거부한다. 내부 디버그 덤프나 0 대체로 처리하지 않는다.
3. **완료 기준은 컴파일된 프로그램의 실행 결과로 검증한다.** MIR 덤프, MLIR 텍스트, 런타임 단위 테스트만으로 주차 완료를 선언하지 않는다.
4. **문서는 구현과 같은 날 정정한다.** 미달 항목은 Known limitations에 기록한다.

### 6.2 보완 스프린트

Week 51 이전에 R1~R3(약 4주)을 먼저 수행하고, R4~R6은 그 기능을 전제로 하는 마일스톤 주차 직전에 배치하는 것을 권장한다.

아래 기간과 "Week N 직전" 표기는 작성 당시(2026-12-08)의 권장안이다. 실제 편성은 6.5와 [`milestone.md`](milestone.md#보완-항목-배치표)를 따른다.

| 스프린트 | 기간 | 범위 | 포함 ID | 완료 기준 |
| :--- | :---: | :--- | :--- | :--- |
| **R1. 정확성 긴급 수정 + 문서 정정** | 1주 | 조용한 오류·크래시·데이터 손실 제거, 미지원 구문 진단화, 공개 문서 정정 | DOC-1~9, LANG-1/2/3/4/8/9(1단계)/14, TOOL-1, GPU-1, WASM-2, MEM-2 | 각 결함의 재현 탐침이 회귀 테스트로 추가되어 통과. `check`를 통과한 UI `pass` 전체가 `test`로 실행 가능(미지원은 E-코드). `fmt` 전후 주석 수 동일 |
| **R2. 메모리 관리 실동작** | 2주 | 일반 경로 Perceus 코드 생성, 스택 승격, 지연 해제, 계약 함수 FBIP, 누수 게이트 | MEM-1/3/4/5/6 | 100만 회 할당 루프 탐침(구조체·리스트·문자열)의 최대 메모리가 반복 수와 무관(≤ 10 MB). JIT 테스트 `reclaimed_on_teardown == 0`. UI 바이너리 ASAN/LSAN 0건. 100만 노드 해제 시 스택 오버플로 0건 |
| **R3. 언어 기능 공백** | 1주 | 다중 파일 모듈, 제네릭 enum, 정수 폭, 테스트 단위 격리 | LANG-5/6/7/10/11/12/13, TOOL-3 | `tests/ui/modules/main_ok.avo` check·test 통과. 형제 모듈 호출 E2E. `Maybe<T>` 예제 실행. `u8` 오버플로 진단·trap 테스트 |
| **R4. 구조적 동시성 실행** | 2주 (Week 52 직전) | async 코드 생성, task 런타임 ABI, 원자적 RC E2E, async fs | CONC-1~4 | `docs/examples/check-only/task-scope.avo`가 `run`으로 실행. 취소 시 `defer` 정리 E2E. `.avo` spawn 스트레스 TSAN 0건. 이 예제를 check-only에서 recipes로 이동 |
| **R5. Release 파이프라인 정상화** | 2주 (Week 54 전) | LLVM IR→오브젝트→링크, BCE while, 벤치마크 재측정 | REL-1/2(측정)/3/4, DOC-2 재검증 | `--release` 바이너리가 LLVM 경로로 생성(도구 없으면 경고 + 폴백). Debug/Release 출력 일치 E2E 전체 통과. 벤치마크 보고서 단일화 |
| **R6. WASM/WASI 정식화** | 2주 (Week 59 전) | WASI import, 힙 런타임, 컴포넌트 ABI, WASI fs/time | WASM-1/3/4/5 | Week 50 `std_fs_path_time` 테스트를 wasmtime(WASI)에서 통과. 리스트·enum·문자열 예제가 WASM에서 Debug와 같은 출력. 컴포넌트를 `wasmtime` component API로 호출 |

#### R1 실행 검증

| 범위 | 변경 및 검증 |
| :--- | :--- |
| LANG-1/2/3/4 | 네이티브 `for`에서 패턴 바인딩과 유니코드 문자 순회를 지원한다. JIT와 AOT에서 정수 0 나눗셈·나머지와 구조체 생성·필드 대입의 불변식 위반에 `E3020`·`E3014`를 검증한다. |
| LANG-8/9/14 | 같은 모듈의 후행 기본 인자를 채운다. 실행할 수 없는 맵·함수 값 및 비동기 실행 구문은 `E4017`, 비동기 문맥 밖의 `await`는 `E4018`을 보고한다. |
| TOOL-1, GPU-1, MEM-2 | 포맷 전후 주석 내용·개수와 멱등성을 비교한다. CPU SIMD의 비융합 반올림과 메서드 receiver의 마지막 사용 이후 `drop` 배치를 검증한다. |
| WASM-2 | Node.js의 코어 모듈 호출과 미지원 연산의 빌드 실패를 검증한다. WIT 선언, WASI 런타임, Component Model의 지원 범위는 릴리스 보고서에 기록했다. |
| DOC-1~9 | 구현과 측정 범위를 릴리스 보고서, 변경 이력, 명세에 반영했다. C `-O3` 대비 성능 목표는 네 워크로드 중 세 개가 미달했다. [Week 31 재측정](../tests/benchmarks/phase2_cpu_report.md) |

`tests/ui/pass` 전체를 순회하는 CLI 회귀 테스트는 `check`에서 정식 오류 코드가 나오거나 `test` 실행이 성공하는지 검증한다. `bank_contract.avo`는 의도된 `E3012` 실패를 검증한다. 시스템 헤더·Python에 의존하는 FFI 픽스처 3개는 별도 FFI 테스트에서 다룬다.

기본 인자 식의 이름은 선언 모듈의 범위에서 해석한다. 가변 인자와 모듈 밖에서 기본값을 확인할 수 없는 인자는 호출할 때 명시해야 한다.

#### R2 실행 검증

| 범위 | 구현과 검증 범위 |
| :--- | :--- |
| MEM-1 | 네이티브 코드 생성에 CFG의 `dup`·`drop`을 연결했다. 검증 범위는 스칼라 리스트, 문자열, 지원되는 레코드, 그리고 옵셔널·`Result`·단말 열거형의 태그 상자다. 단말 열거형은 제네릭이 아니고 변형이 단위 변형이거나 스칼라·`str`만 담는 튜플 변형인 열거형이다. 태그 상자는 타입마다 자식 스캐너를 만들어, 상자를 해제할 때 문자열·레코드·열거형 페이로드도 함께 해제한다. `?`, `??`, `Some`·`Ok`·`Err`, 열거형 생성자를 지원한다. 힙 페이로드를 꺼내는 `?`는 상자를 소비하므로 페이로드를 복제한 뒤 상자를 해제한다. 사용자 함수 호출도 지원한다. 힙 인자는 빌려서 넘기고, 반환값은 호출자가 소유한다. 트리 MIR 경로는 참조 계수를 다루지 않으므로, 네이티브 CFG 함수는 다른 네이티브 CFG 함수, FBIP 함수, `print`, 내장 메서드만 호출할 수 있다. 매개변수·반환값·지역 변수·임시 변수가 모두 `i64`·`bool`·`()`인 함수는 힙 값을 주고받지 않으므로, 트리 경로에 남아 있어도 네이티브 함수가 호출할 수 있다. `mut` 매개변수는 두 경로 모두 호출자 슬롯의 주소로 받는다. 네이티브 호출자는 `mut` 인자로 넘긴 지역 변수를 스택 슬롯에 복사해 주소를 넘기고, 호출 뒤 다시 읽는다. 네이티브 피호출자는 진입할 때 값을 읽고 반환하기 직전에 되쓴다. MVS가 호출 동안 배타적 접근을 보장하므로 이 복사는 관찰되지 않는다. Perceus는 재대입된 힙 `mut` 매개변수의 이전 값을 해제하지 않으므로, 그런 본문은 트리 경로를 사용한다. 레코드의 스칼라 필드 대입과 복합 대입(`self.hits += n`)은 트리 경로처럼 제자리에서 바꾼다. CFG MIR은 `defer` 본문을 각 출구에 인라인으로 하강하므로 네이티브 본문도 그대로 실행한다. 이 집합은 최대 고정점으로 계산한다. 내장 메서드는 `str`의 `len`·`contains`·`starts_with`·`ends_with`·`compare`·`trim` 계열·`to_upper`·`to_lower`·`replace`·`repeat`·`slice`·`pad_left`·`pad_right`와 스칼라 리스트의 `len`·`push`다. 문자열을 돌려주는 런타임 함수는 매번 새 문자열을 할당하므로 결과를 호출자가 소유한다. 변수 첨자 읽기도 지원하며, 범위 밖이면 두 경로 모두 0을 돌려준다. 내장 메서드의 수신자는 `s.label.len()`처럼 레코드 필드 하나를 거쳐도 된다. `requires`·`ensures`·`old()`가 있는 함수는 트리 래퍼가 계약을 검사하고 네이티브 본문을 호출한다. JIT에서 네이티브 함수는 호출 뒤 트랩 상태를 확인해 계약 위반을 전파한다. impl 메서드도 함수와 같은 고정점에서 선택한다. `.m(recv, ...)` 호출은 수신자의 타입으로 `Type::m` 본문을 찾는다. Perceus는 모든 `.m` 호출 지점에 이름이 `m`인 첫 메서드의 매개변수 모드를 쓰므로, 모드가 그와 다른 메서드는 네이티브 호출 대상에서 뺀다. FBIP 승격으로 `self`를 소유하는 메서드도 네이티브 경로에서 생성한다(MEM-6). 구조체 `invariant`는 트리 경로처럼 값을 만드는 지점에서 검사한다. 필드 읽기, 리터럴, 산술, 비교, `and`·`or`, `str`의 `==`·`!=`로 이루어진 조건은 네이티브로 평가하고, 위반은 같은 `E3014` 트랩으로 보고한다. 트리 경로가 검사하지 않는 매개변수 진입·반환 시점의 검사는 네이티브에서도 건너뛴다. 리스트를 도는 `for`는 CFG MIR에서 첨자 반복으로 하강한다. 트리 경로처럼 리스트와 길이를 한 번만 읽고, 매 반복마다 원소를 바인딩한 뒤 본문 전에 첨자를 늘린다. 바인딩이나 `_` 패턴을 쓰는 반복만 해당하며, 다른 반복 대상과 패턴은 기존 `IterNext`로 남는다. `str` 원소 리스트도 지원한다. 마지막 소유자가 해제하면 `avocet_list_drop_str`이 원소 문자열을 먼저 해제하고, `push`는 넣는 문자열을 복제해 리스트가 따로 소유한다. Perceus FBIP가 레코드를 제자리에서 재사용하는 본문(`drop_reuse`·`switch_reuse`·`alloc_at`)도 필드가 모두 스칼라인 레코드에 한해 네이티브로 생성한다. 빠른 경로에서 바꿀 필드의 피연산자는 모두 저장 전에 읽으므로 `P { x: p.y, y: p.x }`처럼 재사용 중인 레코드의 필드를 읽어도 된다. 생략한 필드의 기본값이 정수·실수·불리언 리터럴이면 CFG MIR이 그 상수를 레코드 생성에 명시적으로 넣는다. 다른 기본값에 기대는 생성은 트리 경로에 남는다. 값 원소 리스트의 첨자 대입과 복합 대입(`xs[i] = v`, `xs[i] += v`)은 `avocet_list_set`으로 제자리에서 바꾸며, 범위 밖 쓰기는 두 경로 모두 아무 일도 하지 않는다. 스택 값은 생성 지점이 CFG 순환 밖에 있으면 블록을 넘어 살아 있어도 된다. 원소가 값이나 `str`인 튜플도 네이티브로 만들고 읽고 해제한다. 코드 생성은 비어 있지 않은 튜플을 항상 힙에 할당하는데, Perceus는 원소에 힙 값이 없는 튜플(`(i64, i64)`)을 참조 계수 대상으로 보지 않아 어느 경로에서도 해제되지 않았다. 이제 비어 있지 않은 튜플은 모두 참조 계수 대상이며, `str` 원소는 튜플과 함께 해제된다. 튜플이나 레코드를 원소로 담은 리스트는 `avocet_list_drop_boxed`가 마지막 소유자가 해제할 때 각 원소의 참조를 지연 해제 큐로 넘겨 해제한다. `for (a, b) in pairs`처럼 이름과 `_`로 된 튜플 패턴도 리스트 반복에서 지원한다. FBIP 전용 경로에는 튜플 해제 규칙이 없으므로 튜플을 쓰는 함수는 그 경로에서 뺐다. `for c in s`는 트리 경로처럼 `s.chars()`가 만든 한 글자 문자열 리스트를 돌며, 반복이 끝나면 그 리스트를 해제한다. 필드 대입 뒤의 `invariant` 검사도 네이티브로 생성한다. CFG MIR의 검사 명령이 바뀐 레코드와 대입 대상의 위치를 함께 가지므로, 위반은 트리 경로와 같은 `field_assign` 트랩과 위치로 보고된다. `and`·`or`의 단락 경로에도 전용 블록을 두었다. 전에는 오른쪽 피연산자에서 마지막으로 쓰는 값이 단락 경로에서 해제되지 않았다(예: `c == "a" or c == "e"`에서 첫 비교가 참일 때의 `c`). 레코드를 필드로 담은 레코드도 지원한다. 레코드의 자식 스캐너가 중첩 레코드를 그 레코드의 스캐너와 함께 지연 해제 큐로 넘기므로, 중첩 레코드의 문자열 필드까지 해제된다. `r.size.x`나 `e.from.name.len()`처럼 여러 단계의 필드 경로도 읽을 수 있다. 튜플·구조체 변형·실수 패턴, 리스트 반복의 반박 가능 패턴(`for Some(v) in xs`), 두 번역기는 모든 폭의 정수를 부호 있는 64비트 워드로 계산하므로, Cranelift가 받는 프로그램에서는 CFG 바인딩의 `i8`~`u64`를 `i64`로 바꾼다. 그래서 `i32`·`u32` 같은 매개변수와 지역 변수, 그 리스트와 튜플도 네이티브 경로에 들어온다. 레코드 필드와 열거형 페이로드의 정수 폭은 그대로라서, 그런 필드를 읽는 함수는 트리 경로에 남는다. 본문이 스칼라만 다루는 함수는 원래 트리 경로에 두지만, 호출에 문자열 리터럴을 넘기면 네이티브로 생성한다. 트리 경로는 그 인자를 할당하고 해제하지 않기 때문이다. FFI, `f32`, 리터럴이 아닌 필드 기본값이 있는 함수는 기존 트리 MIR 경로를 사용한다. 제네릭 함수의 단형화는 이제 `lower_and_check`에서 Perceus보다 먼저 실행한다. 이전에는 코드 생성 직전에 실행해서, 인스턴스가 Perceus가 타입 매개변수 기준으로 넣은 `dup`·`drop`을 그대로 가졌다. 단형화로 인스턴스가 생기면 모든 CFG 본문을 트리 본문에서 다시 만든다. 그래서 호출자는 인스턴스 이름을 부르고, 인스턴스는 구체 타입으로 분석되어 네이티브 경로 후보가 된다. 제네릭 호출이 없는 프로그램의 MIR은 바뀌지 않는다. `f64`도 지역 변수, 매개변수, 반환값, 레코드 필드, 태그 상자 페이로드, 리스트 원소로 지원한다. 사칙연산·비교·단항 `-`·복합 대입, `print`, 문자열 보간을 네이티브로 생성한다. 리스트 런타임과 `Some`·`Ok`·`Err` 생성 함수는 64비트 정수 인자를 받으므로 `f64`는 비트 패턴으로 넘긴다. `%`는 실수에 지원하지 않는다. CFG MIR은 `and`·`or`를 단락 평가 분기로 하강한다. `/`·`%`는 0과 -1이 아닌 상수로 나눌 때만 지원한다. 네이티브 경로에는 0 나눗셈 트랩이 없기 때문이다. 리터럴, 옵셔널, `Result`, 튜플 열거형 변형으로 이루어진 `match`는 CFG MIR에서 명시적인 검사 사슬로 하강한다. 태그는 `variant_tag`, 페이로드는 `variant_field`로 읽는다. 패턴 바인딩은 실제 대입이 되며, Perceus는 힙 페이로드를 바인딩에 복제한다. 가드가 실패하거나 검사가 어긋나면 선행 블록이 하나뿐인 블록을 거쳐 다음 갈래로 가므로, 그 경로에서 죽은 값은 그 블록에서 해제된다. 다른 패턴을 쓰는 `match`는 기존 `SwitchMatch`로 남는다. 단위 열거형 변형 값은 임시 변수에 담아 Perceus가 해제한다. 스칼라를 담는 옵셔널과 `Result`(예: `i64?`)도 태그 상자를 할당하므로 이제 참조 계수 대상이다. 이전에는 어느 경로에서도 해제되지 않았다. 스칼라 단항 연산 `-`·`not`도 지원한다. `std.core`·`std.collections`의 런타임 메서드도 네이티브로 호출한다. `str`의 `split`·`lines`·`find`·`parse_int`·`parse_float`·서식 지정 보간, `i64`·`f64`의 서식과 `to_fixed`, `[str]`의 `join`, 리스트의 `reversed`·`slice`·`concat`·`sorted`가 해당한다. 리스트를 복사하는 런타임 함수는 원소 워드만 옮기므로, 힙 원소 리스트의 결과에는 `avocet_list_dup_elems`로 원소마다 참조를 하나씩 더한다. 옵셔널·`Result`·리스트의 `==`·`!=`와 `x == none`, `f64(n)` 같은 수 변환도 네이티브로 생성한다. 힙 원소 리스트의 첨자 대입은 `avocet_list_replace`로 새 원소를 넣고 밀려난 원소를 해제한다. 범위 밖 쓰기에서는 넣으려던 값을 해제한다. `xs[i].name`처럼 리스트 원소의 필드도 읽을 수 있다. `map`·`filter`·`sort_by`는 HIR에서 `$out` 같은 지역 변수를 쓰는 반복으로 펼쳐지는데, 이 이름이 한 본문에서 겹쳤다. Perceus는 메서드 수신자를 이름으로 찾으므로, 같은 이름의 바인딩이 서로의 생존 구간을 늘려 정의 전 `drop`과 여분의 `dup`이 생겼다. 이제 이 지역 변수 이름에는 지역 변수 번호를 붙인다. 블록 식의 꼬리가 그 블록의 바인딩을 읽으면(`{ let out = []; ...; out }`) CFG MIR이 값을 `StorageDead` 전에 임시 변수로 옮긴다. `push`를 막는 스택 리스트 조건도 본문 전체가 아니라 스택 리스트를 받은 바인딩에만 적용한다. `std.fs`·`std.path`·`std.time` 호출도 네이티브로 생성한다. 파일·경로 함수는 런타임이 새 문자열이나 `Result`·옵셔널 상자를 돌려주므로 결과를 호출자가 소유한다. `std.time.Duration`·`Instant`는 Perceus가 세지 않는 나노초 워드라서, 생성 함수와 메서드(`as_millis`, `mul`, `plus`, `since`, `elapsed` 등)를 트리 경로와 같은 정수 명령으로 만든다. `d.div(n)`은 0과 -1이 아닌 상수로 나눌 때만 네이티브로 생성한다. 태그 상자 페이로드로 값 리스트와 `str` 리스트도 지원하므로 `fs.read_lines`의 `Result<[str], str>`도 함께 해제된다. CFG MIR의 빈 튜플 `()`은 코드 생성 전에 `()` 상수와 `()` 타입으로 바꾼다. 값이 정수·`f64`·`bool`·문자열인 상수 참조(`const(default_times)`)도 코드 생성 전에 그 리터럴로 바꾼다. 매개변수 기본값이 상수인 호출도 네이티브로 생성된다. 리스트 반복의 반박 가능 패턴(`for Some(v) in xs`, `for Ok(n) in rs`)은 CFG MIR에서 `match`와 같은 검사 사슬로 하강한다. 첨자를 먼저 늘리고, 패턴이 맞지 않으면 선행 블록이 하나뿐인 블록을 거쳐 헤더로 돌아가므로 그 원소는 그 블록에서 해제된다. 옵셔널·`Result` 상자를 원소로 담은 리스트(`[i64?]`, `[str?]`, `[Result<i64, str>]`)는 `avocet_list_drop_boxed`가 16바이트 상자와 그 페이로드를 해제하며, `xs.push(none)`도 지원한다. `std.arena.Pool<T>`도 네이티브로 생성한다. 네이티브 경로가 만든 풀(`avocet_arena_new_owned`)은 담은 값마다 참조를 하나씩 소유한다. 생성할 때 값 타입의 해제 방법(워드·문자열·스캐너가 있는 힙 상자)을 기록해, `clear`나 풀 해제가 남은 값을 지연 해제 큐로 넘긴다. `insert`와 `set`은 넣는 값을 복제하고, `set`은 밀려난 값을 해제한다(`avocet_arena_replace`). `get`은 값을 복제해 `Some` 상자에 담고, `remove`는 풀의 참조를 상자로 옮긴다. 트리 경로가 만든 풀은 참조를 소유하지 않으므로(`avocet_arena_owns`), 네이티브 함수가 그런 풀을 받으면 밀려난 값을 해제하지 않고 꺼낸 값은 복제한다. `Id<T>`와 `Id<T>?`는 Perceus가 세지 않는 워드이며 `none`은 0이다. `id.index`·`id.generation`도 네이티브로 읽는다. 레코드 필드로 `Id`·`Id?`·`std.time` 워드와 값·문자열 리스트를 지원하므로 그래프·트리·이중 연결 리스트 레코드가 네이티브 경로에 들어온다. 옵셔널 레코드 상자에서 `?`로 값을 꺼낼 때는 페이로드를 복제한 뒤 상자를 해제한다. FBIP 재사용도 문자열·리스트 필드가 있는 레코드로 넓혔다. 재사용할 때 `alloc_at`이 그대로 두지 않는 힙 필드를 해제하며, AOT의 헤더 검사 융합은 해제할 필드가 없을 때만 쓴다. 스택 레코드는 정적 헤더라서 `avocet_drop_reuse`가 토큰을 주지 않으므로, 본문에 스택 값이 있어도 재사용을 막지 않는다. 탈출 분석은 `a ?? b`의 결과와 힙 필드 읽기 결과를 원래 값의 별칭으로 본다. 전에는 `pool.get(id) ?? Cell { hits: [] }`의 기본값이 스택에 놓인 뒤, 꺼낸 리스트에 `push`하거나 값을 풀에 넣어 스택 메모리가 프레임 밖으로 새어 나갈 수 있었다. `f32`도 지역 변수, 매개변수, 반환값, 레코드·튜플 필드, 태그 상자 페이로드, 리스트 원소로 지원한다. 리스트와 상자는 트리 경로처럼 32비트 비트 패턴을 0으로 확장한 워드로 저장하고, 출력과 보간은 `f64`로 넓혀 한다. CFG MIR의 실수 리터럴에는 타입이 없으므로, Cranelift가 받는 프로그램에서 `f32` 자리에 쓰인 리터럴을 `f32(...)` 변환으로 감싼다. 트리 경로도 `f32` 리터럴을 `f64` 값에서 반올림하므로 결과가 같다. `std.par.map`·`zip_map`·`reduce`만 반환하는 함수(`requires`와 매개변수 스칼라 필드 읽기는 허용)는 SIMD·GPU 하강을 유지하도록 트리 경로에 두고, 네이티브 함수가 호출할 수 있게 했다. 이런 함수는 리스트를 빌려 읽고 새 리스트나 스칼라를 돌려주므로 네이티브 피호출 함수와 같은 규약을 따른다. 다른 모듈의 함수도 네이티브 본문에서 호출한다. 작업 공간의 모듈은 의존 대상부터 컴파일하므로, 각 모듈은 컴파일을 마치면 네이티브 규약을 따르는 내보낸 함수(`ProgramMeta::native_exports`)를 다음 모듈에 넘긴다. 이런 함수는 힙 인자를 빌리고 호출자가 소유할 값을 돌려준다. 네이티브·FBIP 본문 가운데 `owned` 힙 매개변수가 없는 함수, 스칼라 전용 함수, `std.par` 커널이 해당한다. 전에는 다른 모듈의 함수를 부르는 함수가 모두 트리 경로에 남아, 돌려받은 문자열과 리스트를 해제하지 못했다([모듈 간 호출 탐침](../tests/workspaces/remediation_r2_modules/app/src/main.avo)). FBIP 본문도 다른 모듈에서는 이런 함수만 호출할 때 네이티브로 생성한다. |
| MEM-3 | `AVOCET_STRICT_ALLOC_AUDIT=1`에서 JIT 테스트를 종료하며 회수한 할당이 하나라도 있으면 실패한다. R2 픽스처 스물두 개에 엄격 검사를 적용했고, Linux sanitizer 잡에서 같은 소스의 네이티브 실행 파일을 검사한다. 이제 본문이 네이티브로 생성된 JIT 테스트에는 엄격 검사가 기본으로 적용된다. 그런 테스트는 네이티브·FBIP·스칼라 전용·`std.par` 커널 함수만 호출하고, 이 함수들은 할당을 남기지 않으므로 종료 시 회수한 할당은 곧 누수다. FFI, `u64`, 비동기처럼 트리 MIR 경로에 남는 테스트 본문은 설계상 참조 계수를 다루지 않으므로 요청할 때만 검사한다. `AVOCET_STRICT_ALLOC_AUDIT=1`은 모든 테스트에, `=0`은 어느 테스트에도 엄격 검사를 적용하지 않는다. 인라인 `test` 본문도 네이티브 함수만 호출하면 같은 경로로 생성한다. CFG MIR의 `assert` 검사는 이제 하강한 조건 피연산자와 메시지 리터럴을 함께 갖는다. 네이티브 본문은 실패한 `assert`를 트리 경로와 같은 트랩(E3099)으로 보고한다. 트랩으로 중단된 테스트는 남은 `drop`을 실행하지 않으므로, 엄격 검사는 끝까지 실행된 테스트에만 적용한다. 현재(Week 53) `tests/ui/pass`에서 일반 실행이 통과하는 169개 중 167개가 엄격 검사도 통과한다. 나머지 둘은 트리 MIR 경로에 남는 픽스처다. 하나는 트리 경로의 구조적 비교를 검사하려고 일부러 `u64` 바인딩을 둔 회귀 픽스처다. 다른 하나는 [제네릭 구조체 픽스처](../tests/ui/pass/remediation_r3_generic_struct.avo)로, 네이티브 경로가 아직 제네릭 레코드를 받지 않는다(MEM-8, Week 54). [값 독립성 픽스처](../tests/ui/pass/mvs_value_independence.avo)는 Week 53부터 엄격 검사를 통과한다. 실행할 수 있는 문서 예제 21개도 모두 엄격 검사를 통과한다. |
| MEM-4 | 비탈출 구조체와 소형 스칼라 리스트를 JIT·AOT 스택 프레임에 생성한다. 루프 안에서는 값과, 값을 옮겨 받은 바인딩이 모두 한 기본 블록 안에서 생성·사용·소멸할 때만 슬롯을 재사용한다. 블록 밖까지 남는 별칭이 있으면 그 함수는 트리 MIR 경로를 사용한다([회귀 픽스처](../tests/ui/pass/remediation_r2_stack_alias.avo)). |
| MEM-5 | 선택적 자기 참조 필드가 있는 레코드의 자식은 지연 해제 큐에 넣는다. 100만 노드 픽스처가 JIT에서 남은 할당 없이 종료했으며, Debug·Release 네이티브 바이너리에서도 종료 결과를 확인했다. |
| MEM-6 | AOT가 단독 소유를 증명한 스칼라 필드 구조체의 갱신은 `requires`를 검사한 뒤 저장소를 재사용한다. 계약이 있는 함수도 빌린 힙 인자만 받으면 일반 경로에서 메모리를 회수한다([계약 탐침](../tests/ui/pass/remediation_r2_contracts.avo)). Perceus가 FBIP 갱신으로 소유(`owned`)로 승격한 매개변수도 이제 네이티브 경로에서 받는다. 본문이 인자를 소비하므로, 트리 경로 호출자는 그런 인자에 참조를 하나 복제해 넘긴다(`ProgramMeta::owned_params`). 전에는 승격된 함수의 본문이 FBIP 경로 조건(예: 문자열 보간)을 벗어나면 트리 경로에 남아 메모리를 회수하지 못했다. `ensures`는 본문이 반환한 뒤 인자를 읽으므로, `ensures`가 있는 함수의 매개변수는 승격하지 않고 빌린다. 제자리 재사용이 인자를 덮어써 사후 조건이 결과를 보게 되는 일을 막는다. `requires`만 있는 함수는 트리 래퍼가 조건을 검사한 뒤, `requires` 검사를 뺀 FBIP 본문을 받은 인자로 호출한다. 재사용 레코드의 `alloc_at`이 일부 필드를 그대로 두면 나머지 힙 필드만 해제하므로, 문자열 필드가 있는 레코드도 스칼라 필드를 보존하며 재사용한다([계약 갱신 탐침](../tests/ui/pass/remediation_r2_ensures.avo)). FBIP 승격으로 `self`를 소유하는 메서드도 같은 규약으로 네이티브 경로에서 받는다. 트리 경로의 메서드 호출은 소유 매개변수에 참조를 하나 복제해 넘긴다(`ProgramMeta::owned_method_params`). 네이티브 함수가 호출할 수 있는 FBIP 메서드는 FBIP 함수처럼 네이티브로 생성한다. 전에는 이런 메서드가 트리 경로에서 재사용한 수신자를 해제하지 않아 반복마다 레코드가 남았다([소유 수신자 탐침](../tests/ui/pass/remediation_r2_receivers.avo)). 모듈 간 호출 경로의 FBIP 재사용은 메모리 관리가 아니라 모듈 시스템에 막혀 있다. 레코드를 다른 모듈로 넘기는 프로그램은 이 작업 전 컴파일러에서도 필드를 읽는 지점에서 코드 생성이 실패한다(`unknown field 'geo.Acc.hits'`). 모듈 간에 오가는 문자열과 리스트는 위 규약으로 해제된다(MEM-1). |
| MEM-7 | MIR 패스 `uniqueness`가 필드·원소 대입과 복합 대입 앞에, 갱신 경로의 객체마다 루트부터 `make_unique`를 넣는다(`o.inner.items[i] = v`는 `o`, `o.inner`, `o.inner.items`). 코드 생성은 헤더 워드가 0이 아닌 객체, 곧 다른 소유자가 있거나 고정·공유·정적인 객체를 한 단계 복사한다. 사본은 힙 자식마다 참조를 하나 더하고, 원래 객체에 대한 참조 하나를 놓은 뒤 그 자리에 들어간다. 헤더가 0이면 복사 없이 제자리에서 갱신하므로 Perceus/FBIP의 제자리 갱신은 그대로다. 리스트 `push`와 풀 `insert`·`set`·`remove`·`clear`는 코드 생성이 수신자 경로에 같은 검사를 한다. `mut` 매개변수는 네이티브 경로에서 복사해 들이고 내보내며, 트리 경로에서 호출자 슬롯 주소로 받으므로 피호출자의 복사가 호출자에게 돌아간다. 트리 경로는 참조를 세지 않으므로, 다른 바인딩도 가질 수 있는 레코드·튜플·리스트·풀을 저장하는 지점(바인딩, 필드, 원소, 생성자, 반환)에서 참조를 하나 더해 공유를 드러낸다. MLIR/LLVM IR은 `avocet_cow_record`·`avocet_cow_list`·`avocet_cow_pool` 런타임 호출로, WebAssembly는 비원자 헤더 검사와 인라인 복사로 같은 규칙을 생성한다. WebAssembly의 `__avocet_rc_inc`·`__avocet_rc_dec`가 `i32.ge_u` 대신 `i32.le_u`로 포인터를 검사해 실제 객체의 참조를 세지 않던 문제도 고쳤다. MIR 최적화도 세 군데 보완했다. 첫째, `dup`/`drop` 쌍 제거가 수신자를 제자리에서 바꾸는 내장 메서드(`ys.push(x)`)를 별칭의 갱신으로 보지 않아, 공유된 리스트가 단독 소유로 보였다. 이제 그 쌍은 제거하지 않는다. 둘째, 탈출 분석은 제자리 갱신되면서 공유되는 값과 힙 값을 필드·원소로 받는 레코드를 힙에 둔다. 스택 레코드는 필드를 해제하지 않기 때문이다. 셋째, 반복문이 읽기만 하는 임시 복사는 공유로 세지 않으므로 기존 스택 승격은 하나도 줄지 않았다. 네이티브 경로는 레코드의 힙 필드 대입(`a.next = Some(a)`, `b.items = fresh`)도 받아, 밀려난 값을 해제한다. [값 독립성 픽스처](../tests/ui/pass/mvs_value_independence.avo)의 16개 결과는 JIT, Debug·Release 실행 파일에서 같고, 수정 전 컴파일러는 모두 틀렸다. [CoW 탐침](../tests/ui/pass/remediation_r2_cow.avo)은 공유·단독 레코드와 리스트, 자기 저장, 힙 필드 교체를 10만 회 반복하며 엄격 검사에서 회수 할당 0건으로 통과한다. Release 실행 파일의 최대 작업 집합은 Windows x86_64에서 약 4.9 MiB다. |
| LANG-6 | 제네릭 enum의 베리언트 생성자는 인자와 기대 타입으로 타입 인자를 정한다(`Maybe.Just(5)`는 `Maybe<i64>`, `Maybe.Nothing`은 기대 타입에서). 패턴은 검사 대상의 타입 인자로 페이로드 타입을 치환하고, CFG 빌더의 베리언트 배치와 네이티브 경로의 단말 열거형 판정도 제네릭 인스턴스를 받는다. 다른 모듈의 제네릭 enum(`mod.Enum`)도 같다. |
| LANG-7 | 64비트보다 좁은 정수(`i8`~`i32`, `u8`~`u32`)의 `+ - * /`, 부호 반전, 복합 대입, 그리고 그 타입으로의 변환(`u8(n)`)은 결과가 범위를 벗어나면 `E3021`(`integer_overflow`)로 trap한다. 절단 대신 trap을 택했다. 트리 경로는 연산 지점에서 검사하고, 네이티브 CFG 경로는 정수 폭을 64비트로 넓히기 전에 좁은 결과 뒤에 같은 타입으로의 변환을 넣어 검사한다(구조체 필드의 복합 대입은 메타데이터의 필드 타입으로 검사). AOT는 종료 코드 101과 `E3021`을 출력한다. |
| LANG-11 | `let` 뒤에 튜플·이름·`_` 패턴을 중첩해 쓸 수 있다(`let (a, (b, _)) = …`, `let mut` 포함). HIR이 숨은 지역 변수에 값을 담고 필드 사영으로 바인딩을 만든다. 매치되지 않을 수 있는 패턴은 `E4012`다. |
| LANG-12 | `Box<str> { … }`를 구조체 리터럴로 파싱하고(조건식 위치에서는 기존처럼 비교식), 명시적 타입 인자 수가 다르면 `E4003`이다. `grammar-ebnf.md`에 `StructLit`과 튜플 패턴을 정의했다. |
| LANG-13 | 완전성 검사가 생성자 기반 usefulness 알고리즘으로 빠진 경우를 중첩 패턴까지 만든다(`Some(Ev.Key(_))`, 최대 16개). 중첩 패턴이 모두 덮인 `match`에 대한 잘못된 `E4012`도 사라졌다. 오류 패턴만 있는 갈래는 덮지 않는 것으로 본다. |
| LANG-15 | 튜플 원소 대입과 복합 대입(`t.0 = v`, `t.1 += 1`)을 트리·네이티브 두 경로에서 생성한다. 공유된 튜플은 MEM-7의 copy-on-write로 먼저 복사한다. |

Week 51 증거: [언어 기능 픽스처](../tests/ui/pass/remediation_r3_lang.avo)의 인라인 테스트 다섯 개는 `AVOCET_STRICT_ALLOC_AUDIT=1`에서 통과하고, `main` 출력은 Debug·Release 실행 파일에서 같다([e2e](../crates/avocet-cli/tests/remediation_r3_e2e.rs)). 같은 e2e가 `u8`·`u16`·`i8` 오버플로 일곱 가지를 Debug·Release 실행 파일과 JIT에서 `E3021`로 확인한다. 제네릭 구조체(`Box<str> { … }`)는 [별도 픽스처](../tests/ui/pass/remediation_r3_generic_struct.avo)로 실행을 확인하지만, 네이티브 경로가 제네릭 레코드를 받지 않아 엄격 검사는 MEM-8(Week 53)로 미룬다. 중첩 튜플과 문자열 리터럴의 필드·원소 대입(`t.1 = "b"`)도 같은 이유로 MEM-8에서 다룬다.

| 범위 | Week 52 구현과 검증 범위 |
| :--- | :--- |
| LANG-5 | 단일 파일 빌드에서 `use a.b`는 빌드하는 파일의 디렉터리 아래 `a/b.avo`를 가리킨다. 형제 모듈 파일도 같은 루트 기준으로 해석한다. CLI는 찾은 파일들을 단일 모듈 패키지의 워크스페이스로 묶어 `check`·`test`·`build`·`run`에 쓰고, 출력 파일은 기존처럼 진입 파일 옆에 둔다. 해당 파일이 없으면 `E4002`이며 메시지에 찾은 경로를 적는다. MCP `avocet_run_tests`도 같은 규칙으로 형제 모듈을 디스크에서 읽어 프로젝트로 실행한다. 저장소의 `tests/ui/modules/temp.avo`는 `use geometry.temp`에 맞게 `geometry/temp.avo`로 옮겼다. |
| LANG-16 | 다른 모듈의 구조체·열거형·상수·메서드를 `모듈.이름`으로 찾는다. HIR과 MIR은 가져온 모듈의 타입 정의를 함께 넘겨 CFG 빌더가 다른 모듈 열거형의 `match`와 구조체 기본값·불변식을 만든다. 코드 생성(JIT·AOT)은 각 모듈의 표 뒤에 다른 모듈의 정의를 정규화한 이름으로 붙이고, 다른 모듈 메서드를 호출 대상에 넣는다. AOT는 메서드를 내보내기(Export) 링크로 선언하고 가져오는 쪽에서 같은 심볼을 가져온다. 다른 모듈의 `EnumId`·`StructId`가 지역 정의를 가리키던 문제(가져온 `t.Unit.Kelvin`이 `Enum.Kelvin`이 되거나 같은 번호의 지역 구조체로 해석됨)와 점이 있는 모듈 경로를 첫 점에서 자르던 문제도 고쳤다. 네이티브 경로는 다른 모듈의 상수를 리터럴로 바꾸고, 네이티브 호출 규약을 따르는 다른 모듈 메서드를 직접 호출한다. |
| LANG-10 | `avocet test`에서 오류가 모두 `test` 블록 안에 있으면 그 테스트만 진단과 함께 실패로 보고하고 나머지를 실행한다(종료 코드 1). 코드 생성이 거부한 테스트도 `E4017`로 그 테스트만 실패한다. 테스트 밖의 오류는 이전처럼 실행을 멈춘다. 워크스페이스 테스트에도 같다. |
| TOOL-3 | `Avocet.lock`의 경로 의존성을 워크스페이스 루트 기준 상대 경로로 기록한다. 루트 밖이면 `../shared`처럼 쓰고, 상대 경로가 없을 때(다른 드라이브)만 절대 경로를 쓴다. |
| TOOL-5 | MCP `avocet_query_symbol`이 `c::sqlite3.h::sqlite3_open`과 `py::numpy::mean`을 `c:`·`py:` 표기와 같게 받는다. |

Week 52 증거: [`main_ok.avo`](../tests/ui/modules/main_ok.avo)는 `check`와 엄격 검사 `test`를 통과한다. [형제 모듈 픽스처](../tests/ui/modules/app.avo)는 다른 모듈의 레코드 필드 읽기, 열거형 `match`, 상수, 메서드를 쓰며 Debug·Release 실행 파일의 출력이 같고 인라인 테스트 세 개가 엄격 검사를 통과한다. 패키지 의존성의 레코드 필드 읽기, 테스트 격리, 상대 경로 잠금 파일은 [e2e](../crates/avocet-cli/tests/remediation_r3_modules_e2e.rs)에서 확인한다. 위 MEM-8 형태(힙 필드 레코드의 메서드 등)는 Week 52 이전에도 단일 파일에서 같은 누수를 보였으며, MEM-8에서 다룬다.

| 범위 | Week 53 구현과 검증 범위 |
| :--- | :--- |
| MEM-8-1 | 네이티브 Perceus 경로가 다음 형태를 받는다. 첫째, 경로를 거친 갱신(`o.inner.x = 5`, `xs[0].x = 7`, `o.inner.items[0] = 9`, `u.1[0] = 99`)이다. 필드·원소 자리의 `make_unique`가 안쪽 레코드·리스트를 복사해 바깥(이미 단독인) 객체에 되써 넣는다. 둘째, 문자열 리터럴을 힙 필드·원소에 저장하는 대입(`a.name = "z"`, `rows[0][0] = "z"`)이다. 리터럴은 불멸 상수(`StaticConst`)라 밀려날 때 해제가 무시된다. 셋째, 레코드 필드나 원소 안 리스트의 `push`(`o[0].items.push(1)`)다. 넷째, 리스트의 리스트(`[[i64]]`, `[[str]]`)로, 새 런타임 함수 `avocet_list_drop_lists`가 안쪽 리스트까지 두 단계로 해제한다. 다섯째, 리스트를 담은 튜플(`(i64, [i64])`)로, 튜플 스캐너가 리스트 원소를 해제한다. 여섯째, 레코드·리스트 페이로드를 가진 열거형(`Shape.Circle(In)`)과 `Result`로, 태그 상자 스캐너가 페이로드 레코드를 지연 해제 큐에 넣는다. 일곱째, `while` 안 `match`로 옵셔널 사슬을 도는 재대입(`cur = m.next`)이다. Perceus가 같은 블록에서 필드를 `dup`하므로 바인딩이 값을 소유한다. 여덟째, 옵셔널 자기 참조 필드가 있는 레코드의 FBIP 재사용이다. 재사용할 때 밀려난 `next`를 옵셔널 레코드 스캐너로 해제한다. 아홉째, 두 `match` 갈래가 같은 이름으로 묶은 패턴 바인딩의 메서드 호출(`v.items.len()`)이다. 코드 생성 전처리가 호출 지점에서 저장 공간이 살아 있는 지역 변수를 골라 `.len(v.items)`로 바꾼다. 작업 중 `dup`/`drop` 쌍 제거의 오류도 찾아 고쳤다. 패턴 바인딩(`xs = variant_field(h, 0)`)이 받은 참조를, 그 사이 `drop(h)`가 상자와 페이로드를 해제할 수 있는데도 지웠다. 이제 바인딩이 읽어 온 값(페이로드·필드·원소의 출처)이 그 사이에 해제되거나 덮어써지면 쌍을 남긴다. |

Week 53 증거: [값 독립성 픽스처](../tests/ui/pass/mvs_value_independence.avo)의 함수가 모두 네이티브로 생성되어 엄격 검사를 통과하고, 16개 결과가 JIT, Debug·Release 실행 파일에서 같다([e2e](../crates/avocet-cli/tests/mvs_value_semantics_e2e.rs)). [커버리지 탐침](../tests/ui/pass/remediation_r2_coverage.avo)은 위 형태와 그림자 바인딩 `match`를 묶어 엄격 검사와 Debug·Release 출력 일치를 확인한다([e2e](../crates/avocet-cli/tests/remediation_r2_e2e.rs)). [MIR 테스트](../crates/avocet-mir/tests/mvs_copy_on_write_tests.rs)는 쌍 제거 수정 전 컴파일러에서 실패한다. `tests/ui/pass` 220개 파일의 JIT 출력과 AOT 실행 결과는 Week 52 컴파일러와 같다. [언어 기능 픽스처](../tests/ui/pass/remediation_r3_lang.avo)도 엄격 검사를 통과하게 되었다. 제네릭 구조체, 힙 필드가 있는 레코드의 메서드, 그런 레코드를 받아 스칼라를 돌려주는 함수는 아직 트리 경로에 남는다. 이 형태들은 Week 54(MEM-8-2)에서 다룬다.

Windows x86_64에서 `avocet build --release`로 생성한 [할당 탐침](../tests/ui/pass/remediation_r2_memory.avo)의 최대 작업 집합은 1만 회 **4.74 MiB**, 100만 회 **5.25 MiB**였다. 구조체, 32원소 리스트, 문자열을 매회 만들었으며, 100만 회 실행 결과는 `500040388890`이다. WSL Ubuntu x86_64에서 Release 네이티브 실행 파일의 최대 RSS는 할당 탐침 **2,944 KiB**, 100만 회 계약 검사 및 FBIP 갱신 탐침 **2,688 KiB**였다.

다음 탐침도 100만 회 실행했다. 인라인 `test`는 모두 `AVOCET_STRICT_ALLOC_AUDIT=1`에서 회수 할당 0건으로 통과한다. 최대 작업 집합은 Windows x86_64 기준이다.

| 탐침 | 매회 하는 일 | Debug | Release | 결과 |
| :--- | :--- | ---: | ---: | :--- |
| [함수 호출](../tests/ui/pass/remediation_r2_calls.avo) | 레코드·문자열·리스트를 함수 사이로 전달 | 4.63 MiB | 4.62 MiB | `1000013888890` |
| [내장 메서드](../tests/ui/pass/remediation_r2_methods.avo) | 문자열 정규화·검사·패딩, 리스트 `push` | 4.65 MiB | 5.23 MiB | `246888890` |
| [계약 함수](../tests/ui/pass/remediation_r2_contracts.avo) | `requires`·`ensures`가 있는 함수로 레코드·문자열 생성 | 4.70 MiB | 4.54 MiB | `500005500000` |
| [태그 상자](../tests/ui/pass/remediation_r2_results.avo) | 옵셔널·`Result`·열거형 생성, `?`·`??`로 문자열 페이로드 추출 | 4.68 MiB | 4.68 MiB | `13124075` |
| [`match`](../tests/ui/pass/remediation_r2_match.avo) | 열거형·`Result`·옵셔널·문자열 리터럴 `match`, 가드, 페이로드 바인딩 | 5.25 MiB | 5.25 MiB | `20109782` |
| [제네릭·`f64`](../tests/ui/pass/remediation_r2_generics.avo) | 제네릭 함수의 `str`·`f64`·`i64` 인스턴스, `f64` 필드·열거형 페이로드·리스트 원소 | 5.07 MiB | 5.05 MiB | `20333332` |
| [메서드·불변식](../tests/ui/pass/remediation_r2_impls.avo) | `invariant`가 있는 레코드 생성, impl 메서드와 트레이트 바운드 제네릭으로 문자열 반환 | 5.06 MiB | 5.06 MiB | `44359997` |
| [`mut` 매개변수](../tests/ui/pass/remediation_r2_mut.avo) | `mut` 리스트·스칼라 인자, `mut self` 필드 갱신, `defer`에서 리스트 `push` | 5.05 MiB | 5.04 MiB | `26000000` |
| [반복·재사용](../tests/ui/pass/remediation_r2_loops.avo) | 정수·문자열 리스트를 `for`로 순회, 루프에서 레코드를 제자리 재사용 | 4.80 MiB | 4.80 MiB | `38333306` |
| [기본값·첨자 갱신](../tests/ui/pass/remediation_r2_updates.avo) | 기본값 필드가 있는 레코드 생성, 정수·실수 리스트 원소 대입과 복합 대입 | 5.22 MiB | 5.21 MiB | `76999997` |
| [튜플](../tests/ui/pass/remediation_r2_tuples.avo) | 스칼라·문자열 튜플 반환, 튜플·레코드 리스트를 튜플 패턴과 이름으로 순회 | 5.23 MiB | 5.23 MiB | `87392843` |
| [문자 반복·필드 불변식](../tests/ui/pass/remediation_r2_checked.avo) | 문자열을 글자 단위로 순회·뒤집기, `invariant`가 있는 레코드의 필드 대입 | 4.89 MiB | 4.88 MiB | `64999994` |
| [중첩 레코드](../tests/ui/pass/remediation_r2_nested.avo) | 문자열 필드 레코드 두 개를 담은 레코드 생성, 리스트로 순회, 필드 경로로 메서드 호출 | 5.21 MiB | 4.81 MiB | `29777786` |
| [정수 폭](../tests/ui/pass/remediation_r2_widths.avo) | `i32`·`u32`·`u8`·`i16` 매개변수·지역 변수, `[i32]` 리스트, `(i32, str)` 튜플 | 5.21 MiB | 5.22 MiB | `6999999` |
| [표준 컬렉션](../tests/ui/pass/remediation_r2_collections.avo) | `split`·`sorted`·`map`·`filter`·`reversed`·`concat`·`join`, 레코드 리스트 `sort_by`, `lines`·`parse_int`·`to_fixed` | 5.43 MiB | 5.42 MiB | `20085000` |
| [경로·시간](../tests/ui/pass/remediation_r2_sys.avo) | `path.join`·`normalize`·`parent`·`extension`·`components`·`with_extension`, `Duration`·`Instant` 연산과 `to_str` | 5.49 MiB | 5.50 MiB | `1820181215` |
| [반박 가능 패턴](../tests/ui/pass/remediation_r2_patterns.avo) | 상수 기본값 인자, `[i64?]`·`[str?]`·`[Result<i64, str>]`를 도는 `for Some(v)`·`for Ok(n)`, `xs.push(none)` | 5.23 MiB | 5.23 MiB | `11749994` |
| [아레나](../tests/ui/pass/remediation_r2_arena.avo) | 문자열·리스트 필드 레코드 풀의 `get`·`set`·`remove`, 오래된 핸들, 이중 연결 리스트 풀, `str` 풀의 `clear` (10만 회) | 5.24 MiB | 5.26 MiB | `14453302` |
| [계약 갱신](../tests/ui/pass/remediation_r2_ensures.avo) | `ensures`가 있는 갱신, `requires`만 있는 스칼라 레코드의 제자리 재사용, 문자열 보간으로 갱신하는 `requires` 함수 | 4.79 MiB | 4.80 MiB | `3000102` |
| [소유 수신자](../tests/ui/pass/remediation_r2_receivers.avo) | `self`를 소비하는 메서드의 문자열 필드 보존 재사용, 문자열 보간 갱신, 스칼라 레코드 갱신 | 5.03 MiB | 5.03 MiB | `4000101` |
| [모듈 간 호출](../tests/workspaces/remediation_r2_modules/app/src/main.avo) | 의존 패키지 함수가 돌려준 문자열·리스트, 다른 패키지 함수에 문자열 인자 전달 (두 패키지 작업 공간) | 5.03 MiB | 5.03 MiB | `13890000` |

`match` 탐침은 이 작업 전 컴파일러로 만든 Release 실행 파일에서 최대 작업 집합이 325.36 MiB였다. 이 작업 전후로 UI 픽스처와 문서 예제의 `avocet test` 결과, `main`이 있는 27개 프로그램의 실행 출력이 모두 같았다.

제네릭·`f64` 탐침은 단형화를 옮기기 전 컴파일러로 만든 Debug 실행 파일에서 최대 작업 집합이 588.50 MiB였다. 단형화를 옮기기 전후로 UI 픽스처와 문서 예제 197개의 `avocet test` 결과와, `main`이 있는 프로그램 중 두 컴파일러 모두 빌드한 20개의 실행 출력이 같았다. 같은 이전 컴파일러로 만든 Debug 실행 파일의 최대 작업 집합은 메서드·불변식 탐침 927.19 MiB, `mut` 매개변수 탐침 297.03 MiB, 반복·재사용 탐침 711.46 MiB, 기본값·첨자 갱신 탐침 450.70 MiB, 튜플 탐침 1,157.56 MiB, 문자 반복·필드 불변식 탐침 3,205.49 MiB, 중첩 레코드 탐침 665.46 MiB, 정수 폭 탐침 419.75 MiB, 표준 컬렉션 탐침 681.76 MiB, 경로·시간 탐침 337.29 MiB, 반박 가능 패턴 탐침 343.34 MiB, 아레나 탐침 323.32 MiB, 계약 갱신 탐침 288.27 MiB, 소유 수신자 탐침 319.23 MiB, 모듈 간 호출 탐침 158.68 MiB였다. 이 컴파일러와 비교해 UI 픽스처와 문서 예제 211개의 `avocet test` 결과와 33개 프로그램의 실행 출력이 같았다. 예외는 이번에 고친 트리 경로 버그를 드러내는 두 픽스처다. 조건 분기로 바로 쓰이는 `==`·`!=`가 옵셔널·`Result`·리스트를 상자 포인터로 비교해서, 이전 컴파일러는 `if o == Some(s)`를 항상 거짓으로 계산했다. 그래서 [회귀 픽스처](../tests/ui/pass/structural_eq_conditions.avo)의 테스트가 이전 컴파일러에서 실패하고, 표준 컬렉션 탐침의 출력이 반복마다 1씩 작았다(`19785000`). 필드 대입으로 불변식을 위반하는 프로그램도 JIT 진단과 AOT 런타임 오류가 같았다.

같은 E2E 테스트는 네이티브 경로의 함수에서 `requires`·`ensures`·`invariant` 위반이 JIT에서 `E3012`·`E3013`·`E3014`로, 네이티브 실행 파일에서 종료 코드 101로 보고되는지 검증한다.

탈출 분석은 `xs.push(v)`처럼 리스트를 제자리에서 바꾸는 내장 메서드의 수신자를 스택으로 승격하지 않는다. 이 호출은 CFG MIR에서 수신자를 인자가 아닌 호출 대상 문자열(`"xs.push"`)로 표현하므로, 이전에는 크기가 고정된 스택 리스트가 될 수 있었다.

재현 명령은 `cargo test -p avocet-cli --test remediation_r2_e2e --offline`이다. ASAN으로 계측한 런타임에 링크한 두 네이티브 탐침을 WSL Ubuntu x86_64에서 실행해 ASAN·LSAN 오류 0건을 확인했다. Linux의 10 MiB 상한과 sanitizer 실행 경로는 [CI 워크플로](../.github/workflows/ci.yml)에 있다.

#### Week 54 엄격 검사와 CoW

- 제네릭 레코드는 구체화된 필드 타입으로 참조를 관리한다. [픽스처](../tests/ui/pass/remediation_r3_generic_struct.avo)가 힙 문자열을 가진 `Box<str>`의 갱신, 제네릭 레코드 불변식, 힙 필드가 있는 레코드의 메서드 및 스칼라 반환 함수, Debug·Release 출력 일치를 검증한다.
- [CLI 회귀 스위트](../crates/avocet-cli/tests/remediation_r1_e2e.rs)는 `tests/ui/pass` 189개 중 169개에 엄격 검사를 적용한다. 이 중 168개가 성공하고 계약 위반 픽스처 하나는 예상한 `E3012`를 반환한다. 기존 프런트엔드 픽스처 16개에는 기대 진단을 고정하고, 환경 의존 FFI 픽스처 세 개는 별도 스위트에서 다룬다. 트리 방출기의 구조적 비교를 의도적으로 검증하는 픽스처 하나에는 엄격 검사를 해제한다. 이 픽스처를 엄격 모드로 `check`하면 힙 값과 `u64` 바인딩이 함께 있는 본문에 `E4017`을 표시한다.
- 엄격 `check`는 Cranelift가 트리 경로로 선택한 힙 사용 본문에 `W4019`를 표시한다. 이 진단은 `u64` 바인딩이나 반환 타입이 있는 본문의 기존 `E4017`과 함께 단일 파일과 작업 공간을 검사한다.
- 계약이 있는 `geo.increment`와 공개 메서드 `geo.Counter.step`에 마지막 사용의 참조를 옮긴다. 호출 뒤에도 원본을 사용하면 참조를 복제한다. 엄격 JIT 테스트가 두 경우를 확인하고, Debug·Release 실행 파일은 100만 회 반복 후 `15890000`을 출력한다. [작업 공간 탐침](../tests/workspaces/remediation_r2_modules/app/src/main.avo)
- Linux CI는 일반 작업 공간 링크 경로에 ASAN 런타임을 연결해 모든 모듈을 함께 실행한다. WSL Ubuntu에서 Rust nightly의 `-Zbuild-std`로 계측한 런타임을 연결하고, ASAN·LSAN 진단 없이 `15890000` 출력을 확인했다. [Linux CI](../.github/workflows/ci.yml)
- 리스트 바인딩의 단독 소유가 모든 유입 경로에서 성립하면 MIR에서 반복 검사를 제거한다. 별칭을 만들거나 호출을 거쳐 단독 소유를 증명할 수 없는 경우와 중첩 필드·원소의 검사는 유지한다. [MIR 회귀 테스트](../crates/avocet-mir/tests/mvs_copy_on_write_tests.rs)

[CoW 탐침](../tests/benchmarks/cpu/cow_loop.avo)은 단독 소유인 힙 리스트의 한 원소를 3천만 회 갱신한다. Windows x86_64의 Core Ultra 9 285K에서 `4567004` 작업 트리의 REL-5 변경 직전과 직후 컴파일러로 같은 소스를 `avocet build --release`로 빌드했다. `avocet check --dump-mir`로 검사 위치를 세고, 각 실행 파일을 번갈아 11회 실행해 프로세스 시작부터 종료까지 잰 시간의 중앙값과 범위를 비교했다. 두 실행 파일 모두 `30000000`을 출력했다.

| 측정값 | REL-5 적용 전 | REL-5 적용 후 |
| :--- | ---: | ---: |
| 루프 본문 `make_unique` | 1 | 0 |
| 실행 시간 중앙값 | 304.46 ms | 313.05 ms |
| 실행 시간 범위 | 301.30–325.05 ms | 300.77–327.65 ms |

이 측정에서 실행 시간 범위가 겹쳤다. MIR 검사 제거는 확인했으며 벽시계 시간 개선은 확인되지 않았다.

#### Week 55 native async와 태스크 스케줄러

- C ABI의 `avocet_task_spawn`은 작업을 스레드 풀에 등록한다. 폴링 콜백이 지연 시간을 반환하면 워커가 작업을 대기열로 돌려보낸다. `avocet_task_await`는 완료를 기다리고 `avocet_task_join`은 기다린 뒤 핸들을 소비한다. 스코프 종료는 등록한 작업의 취소와 완료를 기다린다. [런타임 회귀 테스트](../runtime/avocet-rt/tests/rt_task_scope_tests.rs)
- 네이티브 `async fn`의 프레임은 결과, 재개 상태, 지역 변수와 임시값을 보관한다. 양수로 호출한 `task.sleep_ms`가 실행을 양보하면 다음 폴링이 같은 프레임을 복원한다. 스칼라 `await` 호출은 피호출 함수의 폴링을 호출 스레드에서 완료한다. [언어 탐침](../tests/ui/pass/remediation_r4_async_poll.avo)이 중첩 호출과 반복문, 지역 변수와 표현식 임시값을 검증한다. Windows에서 엄격 JIT와 Debug·Release를, WSL Ubuntu에서 엄격 JIT와 Release를 검증했다. 실행 파일의 출력은 `94`였다.
#### Week 56 구조적 동시성 완료 (CONC-1, CONC-3, CONC-4)

- 네이티브 `task.scope`와 `spawn`이 인라인 클로저를 실행하고 자식 종료를 기다린다. 실행 가능한 [태스크 스코프 예제](examples/recipes/task-scope.avo)는 두 작업의 합 `42`를 출력한다.
- [CLI 회귀 테스트](../crates/avocet-cli/tests/remediation_r4_e2e.rs)는 엄격 JIT 및 Debug·Release 실행 파일에서 취소 시 `defer`가 역순으로 실행되는지 확인한다. 이 테스트는 `std.fs.write_text_async`와 `std.fs.read_text_async`를 사용한다. 별도 케이스에서 워커 결과와 트랩 전달, 튜플의 참조 계수, 중첩 타임아웃을 확인한다.
- [Avocet 스폰 스트레스](../tests/ui/pass/remediation_r4_threads.avo)는 원자적 RC로 승격된 레코드의 문자열과 문자열 리스트를 부모와 두 자식이 함께 사용한다. WSL Ubuntu에서 ThreadSanitizer로 계측한 런타임으로 빌드해 실행한 결과는 `420000`이며 경쟁 상태 보고는 0건이었다. 같은 탐침을 CI에서 실행한다.

#### Week 57 LLVM Release 경로 (REL-1, REL-3, DOC-9)

- 지원되는 호스트 단일 모듈은 LLVM IR을 `clang -O3` 또는 `llc -O3`로 컴파일한 다음 기존 Avocet 런타임 링커로 실행 파일을 만든다. 미지원 구성과 LLVM 도구 부재는 경고 후 Cranelift로 폴백한다.
- [Release E2E](../crates/avocet-cli/tests/release_build_e2e.rs)는 실제 LLVM 오브젝트의 문자열·정수·불리언 출력, 리스트 인덱스 접근과 copy-on-write를 검증한다. Debug, LLVM Release, 도구 부재 폴백의 출력을 비교하며 Linux CI는 LLVM 경로 선택을 필수로 검사한다.
- MLIR은 텍스트를 방출하고 내장 검증기와 외부 `mlir-opt`를 사용한다. 미연동 C API 브리지와 `mlir-sys` 기능을 제거했다. [백엔드 구현 범위](../crates/avocet-codegen-mlir/README.md)

#### Week 58 CPU·SIMD 성능 재측정 (REL-2 측정, REL-4/5, DOC-2/7)

- `sort_bench`의 MLIR 분석에서 경계 검사 15개 중 6개를 제거했다. 분기에서 인덱스를 덮어쓰면 해당 검사 근거를 재사용하지 않으며 LLVM 실행 파일에서 범위 밖 접근이 트랩을 일으키는 것을 확인했다.
- CPU·CoW·SIMD 수치와 재현 명령은 [Week 58 통합 성능 보고서](reports/week58-performance.md)에 기록했다. CPU 세 항목이 C `-O3`의 90%에 미달했다. SIMD는 Cranelift가 호출하는 런타임 커널을 측정했고, MLIR 벡터 IR은 별도로 검사했다.

#### Week 59 맵·클로저 값과 콜백 (LANG-9, FFI-2, FFI-4)

- 네이티브 맵은 리터럴, 키 조회, 길이와 copy-on-write 원소 대입을 지원한다. 함수 값과 클로저를 저장·전달·반환할 수 있고, 클로저는 생성 시 불변 캡처를 보관한다. [실행 예제](examples/README.md#맵과-함수-값)
- C는 정해진 함수 포인터·컨텍스트 ABI를 통해 같은 스레드에서 동기 재진입한다. 호출 중 캡처한 문자열과 리스트를 고정한다. Python은 Avocet 클로저를 소유하지 않으며, 네이티브 `py.Object`의 마지막 해제는 GIL을 잡고 `Py_DecRef`를 호출한다. [소유권 규칙](spec/avocet-spec.ko.md#3-메모리-모델-및-배타적-접근-규칙-mvs--perceus)
- [Week 59 CLI 테스트](../crates/avocet-cli/tests/week59_values_e2e.rs)는 엄격 JIT와 Debug·Release에서 맵·클로저 소유권과 C 재진입, 프로세스 종료 전 CPython 종료자를 확인한다. Linux CI는 실제 C 컴파일러와 CPython을 요구한다.

#### Week 60 통합 회귀와 `v0.1.0-beta.4`

릴리스 게이트별 결과와 재현 명령은 [릴리스 검증 보고서](reports/phase4a-v0.1.0-beta.4.md)에 있다. 릴리스 워크플로는 [`beta4_release_qa_e2e`](../crates/avocet-cli/tests/beta4_release_qa_e2e.rs)와 보완 스위트(R1~R4, MVS, LLVM Release, Week 59)를 Release 프로필로 실행한다.

- `tests/ui/pass` 194개 중 180개가 `check`와 `test`를 모두 통과하고, 그중 179개는 엄격 검사에서 통과한다. 목록으로 관리하는 check-only 11개는 `E4017` 7개와 의도한 프런트엔드 진단(`E2041`·`E4001`) 4개다. 환경 의존 FFI 픽스처 3개는 FFI 스위트가 다룬다.
- Windows에서 `--release`로 빌드한 R2 탐침 22개의 최대 작업 집합은 4.22~5.28 MiB였다. Linux의 10 MiB 상한, ASAN·LSAN·TSAN, LLVM Release 경로 선택은 CI에서 검사한다. 이 검증 호스트에는 LLVM 도구가 없어 Cranelift 폴백 경로만 실행했다.

Known limitations(`v0.1.0-beta.4` 기준):

- 다음 구문은 `check`에서 `E4017`로 보고한다: 워드 크기가 아닌 값이나 가변 매개변수를 담는 async 프레임, 지원하지 않는 타입·연산을 쓰는 태스크·맵·호출 가능 값, 비지역 가변 인자.
- 맵 순회는 네이티브 코드로 생성하지 않는다.
- C 콜백은 `int64_t (*)(void *, int64_t)` 형태의 동기 호출만 지원한다.
- Python FFI는 키워드 인수와 `py.Object`의 메서드 호출을 지원하지 않는다.
- CPU 벤치마크 세 개가 C `-O3`의 90%에 미달한다(REL-2, Week 79~82).
- WASI와 Component Model은 Week 61~62에서 다룬다(R6).
- CI의 ASAN 잡은 Cranelift `aot_build_tests`·`ui_jit_tests`를 제외한다(CI-7, Week 70). CPython 자체(`libpython`)가 남기는 누수는 LSAN에서 억제한다.
- 남은 보완 항목과 배치 주차는 [보완 항목 배치표](milestone.md#보완-항목-배치표)를 따른다.

#### Week 61 코어 WASI 실행과 힙 값 (WASM-1, WASM-5)

- `wasm32-wasip2`의 코어 모듈은 `print`를 WASI Preview 1 `fd_write`로 연결한다. Wasmtime 검증은 리스트 확장과 copy-on-write, 열거형 페이로드, UTF-8 문자열, 풀 복사와 오래된 핸들 무효화의 출력을 네이티브 Debug 빌드와 비교한다. 범위 밖 리스트 접근과 메모리 증가 후 기존 바이트 보존도 검사한다. [CLI 테스트](../crates/avocet-cli/tests/wasm_cli_e2e.rs)
- 교차 컴파일 CI에서는 Wasmtime 설치와 import가 성공해야 하며, Wasmtime을 사용할 수 없으면 CLI 테스트가 실패한다. [CI 워크플로](../.github/workflows/ci.yml)
- 코어 모듈은 참조 계수를 copy-on-write에 사용하며, 할당한 선형 메모리는 인스턴스가 종료될 때 회수된다. 실행 중 메모리 재사용과 `std.par` 커널은 남은 과제다.

#### Week 62 Component Model과 WASI 파일시스템·시간 (WASM-3, WASM-4)

- `wasm32-wasip2` 빌드가 WIT와 일치하는 canonical ABI 컴포넌트를 생성한다. Wasmtime Component API로 UTF-8 문자열, 리스트, 레코드, 열거형, `Option`·`Result`를 교환하고 `mut` 레코드의 변경 결과를 확인한다. [ABI 테스트 예제](../tests/wasm/component_values.avo) · [Wasmtime 호스트](../tests/wasm/host_component.py)
- Preview 2 컴포넌트에서 `print`, `std.fs`, `std.path`, `std.time`을 사용할 수 있다. Week 50의 `std_fs_path_time` 테스트 5개를 컴포넌트에서 실행하고, 같은 프로그램의 `wasi:cli/run` 표준 출력과 호스트가 열어 주지 않은 경로의 접근 실패도 검증한다. [CLI 테스트](../crates/avocet-cli/tests/wasm_cli_e2e.rs)

### 6.3 기존 마일스톤 주차에 흡수할 항목

2026-12-09에 남은 항목을 모두 [`milestone.md`](milestone.md#보완-항목-배치표)의 정규 주차로 편성했다. 아래 주차는 새 번호이며, 괄호 안은 이전 계획의 주차다.

| 항목 | 흡수 주차 | 이유 |
| :--- | :--- | :--- |
| LANG-9 2단계(맵·클로저 값 코드 생성), FFI-2, FFI-4 | Week 59 | 직렬화(Week 63, 기존 51)와 콜백에 맵·클로저가 필요함. 클로저 캡처 규칙과 언어 간 소유 규칙을 같이 정함 |
| FFI-1 (`#include` 해석) | Week 65 `std.db` (기존 53) | SQLite/PostgreSQL 헤더 처리에 필요 |
| GPU-2/3/5, GPU-4 문서화 | Week 66 `std.par`/`std.tensor` (기존 54) | 텐서·행렬 연산과 DLPack 연동 주차 |
| CI-3 (실제 LLM 벤치마크) | Week 68 (기존 56) | 원래 계획된 실전 자가 치유 벤치마크 |
| STD-1 (`.avo` 선언 소스), TOOL-2, TOOL-4 | Week 69 `avocet doc` (기존 57) | 문서 생성 입력과 개발 경험 개선 |
| CI-1/2/4/5/7, FFI-3 | Week 70 보안·감사 (기존 58) | 테스트 신뢰성 점검 주차 |
| REL-2 달성(성능 튜닝) | Week 79 ~ 82 (기존 67 ~ 70) | 최종 성능 리포트 전 목표 달성 |

### 6.4 의존 관계

```text
MEM-2 ──▶ MEM-1 ──▶ MEM-4, MEM-5, MEM-6 ──▶ MEM-3(누수 게이트 활성화)
                └──▶ REL-2(재측정)
CONC-2 ──▶ CONC-1 ──▶ CONC-3, CONC-4
REL-1 ──▶ REL-2, REL-4, DOC-7(SIMD 재측정)
WASM-2 ──▶ WASM-1 ──▶ WASM-3, WASM-4
LANG-9(2단계) ──▶ FFI-2
```

- MEM-2를 고치기 전에 MEM-1을 적용하면 use-after-free가 생긴다. 반드시 R1에서 먼저 처리한다.
- MEM-3의 누수 게이트를 MEM-1보다 먼저 켜면 거의 모든 JIT 테스트가 실패한다. R2 마지막 단계에서 켠다.

### 6.5 일정 영향

- 진행 현황(2026-12-10, `v0.1.0-beta.4`):
  - R1과 R2는 완료했다.
  - R2 이후 발견한 MEM-7(MVS copy-on-write)도 해결했다.
  - Week 51(R3-1)에 LANG-6/7/11/12/13/15를 해결했다.
  - Week 52(R3-2)에 LANG-5/10/16, TOOL-3/5를 해결해 R3를 마쳤다.
  - Week 53~54에 MEM-8, MEM-6 잔여, CI-6, REL-5를 해결했다.
  - Week 55~56에 R4(CONC-1~4), Week 57~58에 R5(REL-1/3/4, REL-2 측정, DOC-2/7/9)를 마쳤다.
  - Week 59에 LANG-9 2단계, FFI-2, FFI-4를 해결했다.
  - Week 60에 통합 회귀를 거쳐 `v0.1.0-beta.4`를 배포했다. [통합 회귀 결과](#week-60-통합-회귀와-v010-beta4)
  - 남은 항목: R6(WASM-1/3/4/5), FFI-1/3, GPU-2~5, CI-1~5, STD-1, TOOL-2/4, REL-2 달성. 배치 주차는 [보완 항목 배치표](milestone.md#보완-항목-배치표)를 따른다.
- 결정: 남은 보완을 Week 51부터 정규 주차로 편성해 `milestone.md`에 반영했다.
  - R3: Week 51~52
  - MEM-8: Week 53~54
  - R4: Week 55~56
  - R5: Week 57~58
  - LANG-9 2단계: Week 59
  - R6: Week 61~62
- 그 결과 원래 Week 51~72 과제가 12주씩 밀려, 전체 일정이 72주에서 84주로 늘었다.
- 원래 Release 7(`v0.1.0-rc.1`, Week 49~60)은 `v0.1.0-beta.4`로 바꿨다. `v0.1.0-rc.1`은 Week 72, `v0.1.0`은 Week 84에 배포한다.
- Release 9(셀프 호스팅)의 일정 압축으로 흡수하는 방안은 택하지 않았다. 그 6주 포팅 계획에는 이미 여유가 없다.

### 6.6 재발 방지

1. **주차 완료 체크리스트에 "실행 증거"를 추가한다.** 완료 기준마다, 컴파일된 `.avo` 프로그램을 Debug·Release로 실행한 출력 비교 테스트를 최소 1개 요구한다.
2. **"check는 통과, run은 실패"를 자동 탐지한다.** CI에서 `tests/ui/pass/*.avo` 전체를 `check`와 `test` 두 경로로 돌려, 앞만 통과하는 파일이 있으면 실패로 처리한다. 의도적인 check-only 파일은 목록으로 관리한다.
3. **건너뛴 테스트를 보고한다.** 의존성 부재로 건너뛴 E2E 수를 CI 요약에 출력하고, 릴리스 QA에서는 0이어야 한다.
4. **보고서 수치는 측정 스크립트 출력만 인용한다.** 벤치마크 보고서에 측정 명령과 커밋 해시를 함께 기록한다.
5. **메모리 회귀 탐침을 상시 실행한다.** R2의 100만 회 할당 탐침을 벤치마크 스위트에 넣어 최대 메모리 상한을 CI에서 검사한다.
