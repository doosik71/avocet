# Avocet (`.avo`) 주간 개발 마일스톤 및 버전 배포 계획

본 문서는 Avocet 언어의 전체 21개월(**총 84주**) 로드맵을 **1주(Week) 단위의 실행 과제**로 분해하고, **한 달 이상(6~12주, 1.5~3개월) 묶음의 버전 배포 계획(Release Train)**을 정의합니다.

---

Week 1~50의 실제 구현 범위와 미달 게이트는 [보완 계획](remediation-plan.md)과 릴리스 QA 보고서에 기록합니다. 아래 표의 완료 기준은 주차별 목표입니다.

Week 50 이후 [보완 계획](remediation-plan.md)의 R1·R2와 MVS copy-on-write(MEM-7)를 마쳤습니다(2026-12-09). 남은 보완 스프린트 R3~R6과 새로 발견한 항목은 Week 51부터 정규 주차로 편성했습니다.

- 원래 계획의 Week 51~72 과제는 12주씩 뒤로 옮겼고, 각 표의 "기존 주차"에 이전 번호를 적었습니다.
- 전체 일정은 72주에서 84주로 늘었습니다. 원래 Release 7(`v0.1.0-rc.1`)이던 Week 49~60은 `v0.1.0-beta.4`가 되었고, `v0.1.0-rc.1`은 Week 72, `v0.1.0`은 Week 84에 배포합니다.
- 항목별 배치는 [보완 항목 배치표](#보완-항목-배치표)에 있습니다.

## 1. 버전 부여 및 배포 원칙 (Versioning & Release Train)

### 1.1. 버전 체계 (SemVer 2.0.0)

- **단위**: 주간 개발은 매주 완료 기준(Weekly Exit Criteria)을 검증하되, **버전 태깅 및 배포는 최소 6주(1.5개월) ~ 최대 12주(3개월) 묶음**으로 수행합니다.
- **버전 진행 단계**:
  - `v0.1.0-alpha.1` ~ `v0.1.0-alpha.3`: 내부·얼리어답터 검증용 알파 릴리스 (문법·IR·AI-JSON 스키마 변경 가능)
  - `v0.1.0-beta.1` ~ `v0.1.0-beta.3`: 네이티브 빌드·AI 툴체인·FFI·GPU 기능 완성 베타 릴리스 (핵심 문법 동결)
  - `v0.1.0-beta.4`: Week 1~50 구현 공백 보완(메모리 회수·MVS·동시성·LLVM Release)과 표준 라이브러리 기반 베타 릴리스
  - `v0.1.0-rc.1`: 표준 라이브러리 및 생태계 검증용 릴리스 후보 (기능 동결, 버그·성능 안정화)
  - **`v0.1.0`**: 셀프 호스팅 컴파일러 검증 완료 및 공식 오픈소스 공개 버전

### 1.2. 릴리스 묶음 및 배포 규칙

- **안정화 주간(Hardening Week)**: 모든 릴리스 묶음의 마지막 1주(장기 묶음은 2주)는 신규 기능 머지를 중단하고 스냅샷 회귀 검증, 벤치마크 KPI 측정, `docs/spec/avocet-spec.md` 동기화, 릴리스 노트 작성에 집중합니다.
- **브랜치 및 태깅**: `main`에서 주간 마일스톤을 통합하고, 릴리스 주간에 `release/v0.1.0-...` 분기 후 모든 CI 게이트 통과 시 서명된 Git 태그(`v0.1.0-...`)를 발행합니다.
- **공통 배포 아티팩트**:
  - 단일 바이너리 `avocet` (Linux x86_64/ARM64, macOS ARM64, Windows x86_64)
  - 컴파일 타임 내장 압축 명세 `docs/spec/avocet-spec.md` (`avocet://spec/compact`) 및 AI-JSON 스키마 파일
  - 변경 이력(`CHANGELOG.md`) 및 마이그레이션 노트

---

## 2. 전체 버전 배포 로드맵 요약 (9개 릴리스 묶음 / 총 84주)

| 릴리스 버전          | 기간 (주차)  | 묶음 길이      | 대응 Phase    | 핵심 마일스톤                                                 | 주요 배포 산출물                                                                                      |
| :------------------- | :----------- | :------------- | :------------ | :------------------------------------------------------------ | :---------------------------------------------------------------------------------------------------- |
| **`v0.1.0-alpha.1`** | Week 1 ~ 6   | 6주 (1.5개월)  | Phase 1A      | End-to-End 수직 슬라이스 & 프로토타입 검증                    | `avocet check`/`test`/`mcp` 초안, `avocet_proto.py` 회귀 기준                                         |
| **`v0.1.0-alpha.2`** | Week 7 ~ 12  | 6주 (1.5개월)  | Phase 1B      | RFC 명세 동결 & 완전한 프론트엔드·포매터                      | 전체 EBNF 파서·AST, 에러 복구, `avocet fmt` 초안                                                      |
| **`v0.1.0-alpha.3`** | Week 13 ~ 22 | 10주 (2.5개월) | Phase 2A      | 정적 타입 체커 & Perceus 메모리 관리 완성                     | 타입 추론·완전성 검사, MVS/Perceus MIR, `avocet-rt`                                                   |
| **`v0.1.0-beta.1`**  | Week 23 ~ 32 | 10주 (2.5개월) | Phase 2B      | 네이티브 AOT, 구조적 동시성 & 코어 MLIR/LLVM                  | Cranelift AOT, `task.scope`, MLIR→LLVM CPU Release                                                    |
| **`v0.1.0-beta.2`**  | Week 33 ~ 40 | 8주 (2개월)    | Phase 3A      | AI-Native 툴체인 완성, SIMD & WASM/ARM64                      | 풀 스펙 `avocet mcp`/`lsp`, VS Code 확장, WASI 0.2 WIT                                                |
| **`v0.1.0-beta.3`**  | Week 41 ~ 48 | 8주 (2개월)    | Phase 3B      | 제로 코스트 C/Python FFI & GPU/Avocet HAL                     | `use c`/`use py` FFI, `std.par` GPU, Fat Binary + HAL                                                 |
| **`v0.1.0-beta.4`**  | Week 49 ~ 60 | 12주 (3개월)   | Phase 4A 전반 | 구현 정합성 회복(보완 R3~R5, MEM-8) & 표준 라이브러리 기반    | `std.core`/`fs`/`path`/`time`, 전 경로 메모리 회수·MVS, `task.scope` 실행, LLVM Release, 맵·클로저 값 |
| **`v0.1.0-rc.1`**    | Week 61 ~ 72 | 12주 (3개월)   | Phase 4A 후반 | WASI 정식화(R6), 표준 라이브러리(`stdlib`) & 생태계 도구 완성 | `std.*` 핵심 모듈, Python/Rust→Avocet 변환기, KPI 검증                                                |
| **`v0.1.0`**         | Week 73 ~ 84 | 12주 (3개월)   | Phase 4B      | 컴파일러 셀프 호스팅 & 공식 오픈소스 런칭                     | Avocet 셀프 호스팅 컴파일러, 공식 문서·패키지 생태계 공개                                             |

---

## 3. 릴리스별 1주 단위 상세 개발 계획

---

### Release 1: `v0.1.0-alpha.1` (Week 1 ~ Week 6 / 6주 · 1.5개월)

- **목표**: `avocet test`와 `avocet mcp`가 Cranelift JIT로 실제 동작하는 최소 수직 슬라이스 완성 및 Python 프로토타입(`avocet_proto.py`)과의 진단 결과 100% 정합성 확보
- **릴리스 게이트**:
  - `avocet test bank_ok.avo` 50ms 이내 네이티브 JIT 통과
  - 외부 AI 에이전트 MCP 자가 치유 루프(`avocet_check` → `avocet_apply_patch` → `avocet_run_tests`) 2회 이내 완주 및 가상 버퍼 응답 10ms 미만
  - AI-JSON v1.0 스키마 유효성 검증 100% 통과

| 주차         | 핵심 주제                           | 주요 구현 과제                                                                                                                                                                                                                                      | 대상 크레이트/경로                                              | 주간 완료 기준 (Exit Criteria)                                                                         |
| :----------- | :---------------------------------- | :-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :-------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------- |
| **Week 1** ✅ | 기반 구축 & 핵심 프론트엔드         | • Cargo Workspace·CI(`cargo-nextest`, `insta`, `sccache`) 셋업<br>• `avocet-diag`: AI-JSON v1.0 스키마, `Span`, `E1xxx` 정의<br>• `avocet-lexer`/`parser`: `fn`, `let`/`mut`, `if`, `return`, `requires`/`ensures`, `test`, `assert` 구현           | `Cargo.toml`, `avocet-diag`, `avocet-lexer`, `avocet-parser`    | `bank_ok.avo` 등 20개 UI 테스트 파일 파싱 통과, 문법 오류 시 패닉 없이 `E1xxx` AI-JSON 출력            |
| **Week 2** ✅ | 정적 분석 & MVS 배타적 접근         | • `avocet-hir`: 심볼 테이블, 함수 경계 타입 검사, 지역 변수 타입 추론<br>• `avocet-mir`: 배타적 가변 접근(`E2041`)·불변 변수 수정(`E2042`) 검사<br>• `avocet-diag`: `E2041`/`E2042` AST 자동 수정 패치(`edits`) 생성                                | `avocet-hir`, `avocet-mir`, `avocet-diag`, `tests/ui`           | `transfer(acc, acc, 300)`에서 `primary`+`conflict` 스팬 및 `.clone()` 패치 정확 출력, 스냅샷 100% 통과 |
| **Week 3** ✅ | Cranelift JIT 실행 & 계약 검증      | • `avocet-codegen-cranelift`: 정수·불리언·조건문·함수 호출·`mut` 포인터 전달 JIT<br>• `requires`/`old(...)`/`ensures` 런타임 단언 코드 생성<br>• `avocet-cli`: `avocet check`, `avocet test` 명령 연결                                              | `avocet-codegen-cranelift`, `avocet-cli`                        | `avocet test bank_ok.avo` 50ms 이내 JIT 통과, 계약 위반 시 `E3012`/`E3013` AI-JSON 출력                |
| **Week 4** ✅ | 내장 MCP 서버 & AI 루프 실증        | • `salsa` 기반 메모리 내 가상 버퍼 검증 파이프라인 연결<br>• `avocet-mcp`: stdio 전송, `avocet_check`, `avocet_apply_patch`, `avocet_run_tests`, `avocet://spec/compact` (`include_str!`) 구현<br>• Cursor / Claude Code 연동 실전 바이브 코딩 검증 | `avocet-mcp`, `avocet-cli`                                      | MCP 자가 치유 루프 2회 이내 완주, 가상 버퍼 검사 10ms 미만 달성                                        |
| **Week 5** ✅ | Phase 0 프로토타입 회귀 대조 & 확장 | • `tools/proto-py/avocet_proto.py` 배치 및 Rust 컴파일러 출력과 자동 회귀 비교 스크립트 작성<br>• `const` 컴파일 타임 상수, 부동소수(`f32`/`f64`), 명시적 형변환(`f64(x)`), 문자열 리터럴/보간 지원 추가                                            | `tools/proto-py`, `avocet-lexer`, `avocet-parser`, `avocet-hir` | Python 프로토타입 3대 데모 및 신규 상수·형변환 UI 테스트 40건 통과                                     |
| **Week 6** ✅ | **`v0.1.0-alpha.1` 안정화 및 배포** | • 금지 패턴(`;`, `::`, `&&`, `\|\|`,`!`,`null`) 전용`E1xxx` 진단 및 패치 보강<br>• 크로스 플랫폼 CI 바이너리 패키징 및 `v0.1.0-alpha.1` 태그 발행                                                                                                   | 전체 워크스페이스, `docs/spec`                                  | CI 그린, `v0.1.0-alpha.1` 바이너리·`avocet-spec.md`·릴리스 노트 배포 완료                              |

---

### Release 2: `v0.1.0-alpha.2` (Week 7 ~ Week 12 / 6주 · 1.5개월)

- **목표**: Phase 1 완료 — EBNF 전체 문법(구조체·불변식·열거형·트레이트·제네릭·`match`·`Option`/`Result`·`defer`·비동기 구문) 파싱 및 에러 복구 완성, 언어 명세 RFC 1차 동결
- **릴리스 게이트**:
  - `docs/spec/grammar-ebnf.md` 전체 문법 100% 파싱 및 AST 생성
  - UI 스냅샷 테스트 100건 이상 및 `proptest` 파서 퍼징 0 크래시
  - `avocet fmt` 정규 포매터(One Obvious Way) 동작

| 주차          | 핵심 주제                               | 주요 구현 과제                                                                                                                                       | 대상 크레이트/경로                            | 주간 완료 기준 (Exit Criteria)                                       |
| :------------ | :-------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------- | :-------------------------------------------- | :------------------------------------------------------------------- |
| **Week 7** ✅  | 구조체·불변식·열거형 프론트엔드         | • `struct` 필드 기본값 및 `invariant` 절 파싱·AST/HIR 모델링<br>• `enum`(튜플형/구조체형 베리언트), `StructLit`, 필드 접근(`.`) 구현                 | `avocet-parser`, `avocet-hir`                 | `Temperature`/`ConfigError` 스펙 예제 파싱 및 HIR 검증 통과          |
| **Week 8** ✅  | 트레이트·구현·제네릭 & 모듈 경로        | • `trait`, `impl [Path for] Type`, 제네릭 파라미터(`<T>`)·인자 파싱<br>• `use Path [as IDENT]` 모듈 임포트 및 `.` 경로 해석 체계 구축                | `avocet-parser`, `avocet-hir`                 | 멀티 파일 모듈 임포트 및 `Printable for Temperature` 해석 통과       |
| **Week 9** ✅  | 컬렉션·Optional/Result·연산자           | • `[T]` 리스트, `{K: V}` 맵, `(A, B)` 튜플, `T?` 축약 문법, 람다(`\|x\| ...`) 구현<br>• `?` 전파, `??` 기본값, `match` 표현식·패턴 가드(`if`) 파싱   | `avocet-lexer`, `avocet-parser`, `avocet-hir` | `load_config` 에러 전파 및 컬렉션 리터럴 예제 파싱·HIR 변환 통과     |
| **Week 10** ✅ | 제어 흐름·`defer`·비동기 구문           | • `while`, `for ... in ...`, `defer` 구문 및 `async fn`/`await` 구문 파싱<br>• 구문 오류 다중 복구(Error Recovery) 고도화 및 동기화 토큰 테이블 완성 | `avocet-parser`, `avocet-diag`                | 깨진 `.avo` 파일 30종에서 패닉 0건, 다중 `E1xxx` 진단 스냅샷 통과    |
| **Week 11** ✅ | 정규 포매터(`avocet fmt`) & 퍼징        | • AST 기반 멱등 포매터(`avocet fmt`) 구현<br>• `proptest` 기반 렉서·파서 랜덤 입력 퍼징 테스트 CI 통합                                               | `avocet-cli`, `avocet-parser`, `tests/ui`     | `fmt(fmt(src)) == fmt(src)` 100% 만족, 퍼징 10만 케이스 크래시 0건   |
| **Week 12** ✅ | **`v0.1.0-alpha.2` RFC 동결 및 배포**   | • RFC-0001~0005 및 EBNF 문법 1차 동결(Phase 1 종료 리뷰)<br>• `avocet-spec.md` 동기화 및 `v0.1.0-alpha.2` 릴리스 배포                                | `docs/rfcs`, `docs/spec`, 전체                | UI 테스트 100+건 통과, `v0.1.0-alpha.2` 태그 및 릴리스 아티팩트 배포 |

---

### Release 3: `v0.1.0-alpha.3` (Week 13 ~ Week 22 / 10주 · 2.5개월)

- **목표**: Phase 2 전반 — 완전한 정적 타입 체커와 MVS + Perceus 정밀 메모리 관리(정확 수명 분석, 빌림 추론, FBIP 제자리 재사용, 64비트 헤더 `avocet-rt`) 완성
- **릴리스 게이트**:
  - `match` 완전성 검사, 제네릭 단형화(Monomorphization), 트레잇 해석 및 `E4xxx` 타입 진단 완성
  - Perceus FBIP(`drop_reuse` + `alloc_at`)로 불변 구조체 갱신 시 `malloc`/`free` 0회 검증
  - 힙 누수 0건(ASAN/Valgrind 검증) 및 대용량 트리 지연 해제(Deferred Drop) 스택 오버플로 0건

| 주차          | 핵심 주제                                    | 주요 구현 과제                                                                                                                                        | 대상 크레이트/경로                              | 주간 완료 기준 (Exit Criteria)                                          |
| :------------ | :------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------- | :---------------------------------------------------------------------- |
| **Week 13** ✅ | 정적 타입 체커 코어                          | • 제약 기반 타입 추론(양방향 타입 검사), 암묵적 숫자 형변환 금지(`E4xxx`)<br>• `Option<T>`/`Result<T, E>`와 `?`/`??` 타입 규칙 검증                   | `avocet-hir`, `avocet-diag`                     | 타입 불일치 시 정확한 기대/실제 타입과 변환 패치 AI-JSON 출력           |
| **Week 14** ✅ | 제네릭·트레잇 해석 & `match` 완전성          | • 제네릭 타입 인자 추론 및 트레잇 바운드 검사<br>• `enum`/패턴 `match` 완전성 검사(Exhaustiveness & Reachability)                                     | `avocet-hir`, `avocet-diag`                     | 누락된 `enum` 분기 자동 생성 패치(`safe_auto_apply`) 스냅샷 통과        |
| **Week 15** ✅ | HIR → MIR 하강 & `defer`/계약 통합           | • 제어 흐름 그래프(CFG) 기반 MIR 빌더 구축<br>• `defer` LIFO 해제 경로(정상 반환 및 `?` 조기 반환 포함) 및 `invariant` 삽입                           | `avocet-mir`                                    | 모든 분기에서 `defer` 및 `invariant` 검증 MIR 그래프 덤프 스냅샷 통과   |
| **Week 16** ✅ | MVS 2급 참조 규칙 & Aliasing 고도화          | • 구조체 필드·반환값에 참조 저장/탈출 원천 차단 검사<br>• 필드 단위·배열 인덱스 경로 기반 정밀 배타적 가변 접근(`E2041`) 확장                         | `avocet-mir`, `avocet-diag`                     | 복합 구조체 Aliasing 테스트 25건 100% 정확 탐지                         |
| **Week 17** ✅ | `avocet-rt` 64비트 객체 헤더 & 힙 할당기     | • 8바이트 단일 헤더(`ref_count` 60b, `kind` 2b, `flags` 2b) 레이아웃 구현<br>• 스레드 로컬 비원자적 RC(`kind=00`) 및 정적 상수(`kind=10`) 경로 구현   | `runtime/avocet-rt`                             | 단위 테스트에서 비원자적 `dup`/`drop` 및 헤더 비트 조작 100% 통과       |
| **Week 18** ✅ | Perceus 정확 수명 분석 & 빌림 추론           | • 마지막 사용 직후 `drop` 삽입(Exact Liveness) MIR 패스 구현<br>• 읽기 전용 매개변수 기본 빌림(Borrowing Inference) 및 탈출 지점 `dup` 삽입           | `avocet-mir`                                    | 읽기 전용 함수 호출 시 생성되는 RC 명령 수 0건 확인                     |
| **Week 19** ✅ | Perceus 재사용 분석(FBIP) & RC 상쇄          | • `drop_reuse(old)` + `alloc_at(token, T)` 매칭 및 제자리 덮어쓰기(Fast Path) / CoW(Slow Path) 생성<br>• 연속 `dup`/`drop` 소거(RC Elision) 패스 구현 | `avocet-mir`                                    | `increment_head(Node)` 예제에서 `rc==1` 시 `malloc`/`free` 0회 검증     |
| **Week 20** ✅ | 탈출 분석(스택 승격) & 지연 해제             | • 비탈출 로컬 구조체·소형 배열 스택 승격(Escape Analysis) 패스<br>• `avocet-rt` 스레드 로컬 프리리스트 기반 지연 해제(Deferred Drop) 구현             | `avocet-mir`, `runtime/avocet-rt`               | 깊이 100만 연결 리스트 해제 시 스택 오버플로 0건, 스택 승격 시 RC 0건   |
| **Week 21** ✅ | Cranelift 백엔드 Perceus·컬렉션 연동         | • Cranelift 코드 생성기에 구조체·열거형·슬라이스·문자열·`avocet-rt` 호출 연결<br>• 제네릭 단형화 파이프라인 연동                                      | `avocet-codegen-cranelift`, `runtime/avocet-rt` | 복합 예제(`Temperature`, `Node` FBIP, `load_config`) 네이티브 실행 통과 |
| **Week 22** ✅ | **`v0.1.0-alpha.3` 메모리 안정화 및 배포**   | • ASAN/LSAN 기반 메모리 누수·UAF 전수 감사<br>• Perceus 성능 프로파일링 리포트 작성 및 `v0.1.0-alpha.3` 배포                                          | `avocet-mir`, `avocet-rt`, `tests`              | 메모리 누수 0건, UI 테스트 200+건 통과, `v0.1.0-alpha.3` 태그 발행      |

---

### Release 4: `v0.1.0-beta.1` (Week 23 ~ Week 32 / 10주 · 2.5개월)

- **목표**: Phase 2 완료 — Cranelift AOT 네이티브 실행 파일 생성, 구조적 동시성(`task.scope`/`async`) 및 스레드 원자적 RC 승격, MLIR `avocet` 다이얼렉트 → LLVM CPU Release 백엔드(C `-O3` 대비 90~100% 성능) 달성
- **릴리스 게이트**:
  - `avocet build`(Debug/Cranelift, 1만 줄 증분 100ms 미만) 및 `avocet build --release`(MLIR→LLVM) 양쪽 경로 완성
  - 핵심 CPU 벤치마크에서 C(`-O3`) 대비 90~100% 실행 속도 달성
  - `task.scope` 동시성 테스트에서 데이터 레이스 0건(TSAN 검증)

| 주차          | 핵심 주제                                          | 주요 구현 과제                                                                                                                                       | 대상 크레이트/경로                                      | 주간 완료 기준 (Exit Criteria)                                   |
| :------------ | :------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------ | :--------------------------------------------------------------- |
| **Week 23** ✅ | Cranelift AOT 오브젝트 & 링커 통합                 | • `cranelift-object` 기반 `.o` 오브젝트 생성 및 `avocet-rt` 정적 링크<br>• `avocet build` / `avocet run` 독립 네이티브 바이너리 출력                 | `avocet-codegen-cranelift`, `avocet-cli`                | Linux/macOS/Windows에서 독립 실행 파일 생성 및 실행 통과         |
| **Week 24** ✅ | 증분 컴파일 캐시(`salsa`) 최적화                   | • 파일/모듈 단위 `salsa` 쿼리 세분화 및 변경 함수 단위 재컴파일<br>• 1만 줄 합성 프로젝트 증분 빌드 벤치마크 구축                                    | `avocet-hir`, `avocet-mir`, `tests/benchmarks`          | 1만 줄 기준 단일 함수 수정 증분 빌드 100ms 미만 달성             |
| **Week 25** ✅ | `async`/`await` 상태 머신 & `task.scope`           | • `async fn` 코루틴 상태 머신 하강 및 `task.scope` 구조적 동시성 스케줄러 구현<br>• 스코프 탈출 고아 태스크 컴파일 타임 차단 및 취소 전파            | `avocet-mir`, `runtime/avocet-rt`                       | `fetch_pair`·`timeout` 병렬 테스트 및 취소 시 `defer` 정리 통과  |
| **Week 26** ✅ | 멀티스레드 원자적 RC 자동 승격                     | • `s.spawn` 경계 통과 객체 트리의 헤더 `kind` 비트 `00 → 01`(원자적) 승격 함수 생성<br>• `std.arena.Pool<T>` / `Id<T>` 순환 자료구조 프로토타입 구현 | `avocet-mir`, `runtime/avocet-rt`, `stdlib`             | TSAN 활성화 멀티스레드 스트레스 테스트 데이터 레이스 0건         |
| **Week 27** ✅ | `avocet-codegen-mlir` 활성화 & `avocet` 다이얼렉트 | • MLIR 텍스트 방출 및 외부 `mlir-opt` 검증 경로<br>• 전용 `avocet` MLIR 다이얼렉트(`avocet.dup`, `drop_reuse`, `alloc_at`, `assume`, `assert`) 정의  | `avocet-codegen-mlir`, `Cargo.toml`                     | MIR → `avocet` MLIR 텍스트 IR 방출 및 `mlir-opt` 검증 통과       |
| **Week 28** ✅ | MLIR 계약 기반 최적화 & `scf`/`memref` 하강        | • `avocet.assume` 범위 전파를 통한 배열 경계 검사 제거 패스<br>• `avocet` 다이얼렉트 → `scf` + `memref` + `arith` 점진적 하강                        | `avocet-codegen-mlir`                                   | 계약 조건이 있는 루프에서 경계 검사 분기 100% 제거 확인          |
| **Week 29** ✅ | MLIR → LLVM IR & `noalias` 네이티브 방출           | • MVS 규칙 기반 함수 매개변수 `noalias` 속성 자동 부여<br>• `memref`/`scf` → `llvm` 다이얼렉트 → LLVM `-O3` 오브젝트 방출(`avocet build --release`)  | `avocet-codegen-mlir`, `avocet-cli`                     | Release 모드 네이티브 바이너리 생성 및 전 기능 테스트 통과       |
| **Week 30** ✅ | 패키지 매니저(`avocet pkg`) & 매니페스트 초안      | • `Avocet.toml` 프로젝트 매니페스트 및 잠금 파일(`Avocet.lock`) 스키마 구현<br>• 로컬/Git 의존성 해석 및 워크스페이스 빌드 연결                      | `avocet-cli`                                            | 멀티 패키지 프로젝트 `avocet build` / `avocet test` 정상 동작    |
| **Week 31** ✅ | Phase 2 성능 벤치마크 & 튜닝                       | • C(`-O3`)/Rust 대비 CPU 핵심 벤치마크(정렬, 트리 갱신, 수치 루프, 파싱) 측정<br>• 핫 루프 인라이닝·스택 승격·FBIP 비율 튜닝                         | `tests/benchmarks`, `avocet-mir`, `avocet-codegen-mlir` | 핵심 CPU 벤치마크 C(`-O3`) 대비 90~100% 수준 달성                |
| **Week 32** ✅ | **`v0.1.0-beta.1` 안정화 및 배포**                 | • Phase 2 종료 QA, 크로스 플랫폼 Release 빌드 패키징<br>• `v0.1.0-beta.1` 태그 발행 및 벤치마크 리포트 공개                                          | 전체 워크스페이스                                       | 모든 Debug/Release 테스트 및 성능 KPI 통과, `v0.1.0-beta.1` 배포 |

---

### Release 5: `v0.1.0-beta.2` (Week 33 ~ Week 40 / 8주 · 2개월)

- **목표**: Phase 3 전반 — AI-Native 툴체인(`avocet mcp` 풀 스펙 + `avocet lsp` + IDE 확장) 완성, MLIR SIMD 자동 벡터화 및 WASM(WASI 0.2 Component/WIT)·ARM64/RISC-V 이식성 확보
- **릴리스 게이트**:
  - `avocet mcp` 전체 도구(`avocet_check`, `avocet_apply_patch`, `avocet_query_symbol`, `avocet_run_tests`, `avocet_slice_context`) 및 3대 리소스 + 가드레일(`W9001`, `escalation_recommended`) 완비
  - VS Code/Cursor 확장 마켓플레이스 프리뷰 패키지 빌드
  - `wasm32-wasip2` WASM Component + WIT 자동 생성 및 JS/Python 호스트 호출 성공

| 주차          | 핵심 주제                                | 주요 구현 과제                                                                                                                                                                                               | 대상 크레이트/경로                         | 주간 완료 기준 (Exit Criteria)                                                  |
| :------------ | :--------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------- | :------------------------------------------------------------------------------ |
| **Week 33** ✅ | MCP 심볼 조회 & 컨텍스트 슬라이싱        | • `avocet_query_symbol`(시그니처·계약·불변식·용례 반환) 구현<br>• `avocet_slice_context`(호출 그래프 기반 최소 의존성 토큰 예산 추출) 구현                                                                   | `avocet-mcp`, `avocet-hir`                 | 대형 프로젝트에서 토큰 예산 내 의존성 추출 및 10ms 미만 응답                    |
| **Week 34** ✅ | MCP 리소스·가드레일 & Streamable HTTP    | • `avocet://project/api-index`, `avocet://diagnostics/live` 리소스 구현<br>• 동일 오류 2회 반복 `escalation_recommended: true` 및 계약 약화 금지 `W9001` 구현<br>• 원격 에이전트용 Streamable HTTP 전송 추가 | `avocet-mcp`, `avocet-diag`                | 가드레일 시나리오(반복 오류, `requires` 삭제 시도) 100% 차단 검증               |
| **Week 35** ✅ | `avocet-lsp` 코어 구현                   | • `salsa` 캐시 공유 기반 진단, 호버(타입·계약), 정의 이동, 자동완성 구현<br>• AI-JSON 패치 기반 LSP Code Action(Quick Fix) 및 인라인 `test` CodeLens 연동                                                    | `avocet-lsp`, `avocet-cli`                 | LSP 프로토콜 통합 테스트 스위트 100% 통과                                       |
| **Week 36** ✅ | VS Code / Cursor IDE 확장 구축           | • `.avo` TextMate 문법 하이라이팅, `avocet lsp`/`avocet mcp` 자동 연결 확장 제작<br>• AI 자가 치유율 벤치마크(30개 코딩 과제) 1차 측정                                                                       | `tools/`, `tests/benchmarks`               | VS Code·Cursor에서 `.avo` 편집·진단·테스트 실행 정상 동작                       |
| **Week 37** ✅ | MLIR `linalg` → `affine` → `vector` SIMD | • `std.par` (`map`, `zip_map`, `reduce`) → `avocet.par_map` → `linalg.generic` 하강<br>• One-Shot Bufferization 및 `vector` 다이얼렉트(AVX-512, ARM NEON, RVV) 자동 벡터화                                   | `avocet-codegen-mlir`, `stdlib`            | `scale_add` 등 수치 루프에서 수동 C SIMD 코드와 동등 처리량 달성                |
| **Week 38** ✅ | WebAssembly (`wasm32-wasip2`) 백엔드     | • 단일 스레드 비원자적 RC 고정 WASM 하강 경로 구축<br>• `pub struct`/`enum`/`fn` → WASI Component Model **WIT** 자동 생성                                                                                    | `avocet-codegen-mlir`, `avocet-cli`        | Avocet WASM 컴포넌트를 JS(Node) 및 Python(wasmtime) 호스트에서 무래퍼 호출 성공 |
| **Week 39** ✅ | ARM64 & RISC-V 크로스 컴파일             | • `--target=aarch64-*`, `--target=riscv64-*` 크로스 컴파일 매트릭스 구성<br>• QEMU/ARM64 러너 기반 CI 테스트 자동화                                                                                          | `avocet-codegen-mlir`, `runtime/avocet-rt` | x86_64, ARM64, RISC-V, WASM 4개 타깃 교차 테스트 통과                           |
| **Week 40** ✅ | **`v0.1.0-beta.2` 안정화 및 배포**       | • MCP/LSP 지연 시간·메모리 점유율 회귀 점검<br>• `v0.1.0-beta.2` 릴리스 및 VS Code 확장 프리뷰 배포                                                                                                          | 전체 워크스페이스                          | MCP <10ms, 4대 타깃 CI 통과, `v0.1.0-beta.2` 배포 완료                          |

---

### Release 6: `v0.1.0-beta.3` (Week 41 ~ Week 48 / 8주 · 2개월)

- **목표**: Phase 3 완료 — 제로 코스트 C/Python FFI(Pinning 4대 규칙, Buffer Protocol, DLPack) 및 이기종 GPU 백엔드(CUDA/PTX + SPIR-V) + `avocet-hal` Fat Binary 완성
- **릴리스 게이트**:
  - 별도 래퍼 없이 `sqlite3.h` 및 NumPy/PyTorch 제로 카피 호출 성공
  - 단일 Fat Binary로 CUDA / Metal / Vulkan / CPU SIMD 자동 디스패치 및 OOM 시 무중단 CPU 폴백 검증
  - FFI(`E6010`, `E6022`, `W6030`) 및 GPU 커널(`E5010`) AI-JSON 진단·자동 패치 100% 통과

| 주차          | 핵심 주제                                 | 주요 구현 과제                                                                                                                                                                                     | 대상 크레이트/경로                               | 주간 완료 기준 (Exit Criteria)                                            |
| :------------ | :---------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------- | :------------------------------------------------------------------------ |
| **Week 41** ✅ | 메모리 Pinning 4대 규칙 & FFI 진단        | • `flags.pinned = 1` 스코프 자동 Pinning, 재진입 콜백 시 강제 CoW, `ffi.PinGuard<T>` 구현<br>• `ffi.View<T>` 탈출 금지(`E6010`), C 포인터 Null 미검증(`E6022`), `defer` 누락(`W6030`) 진단 및 패치 | `avocet-mir`, `avocet-ffi`, `runtime/avocet-rt`  | Pinning 4대 규칙 및 `E6010`/`E6022`/`W6030` 스냅샷 테스트 100% 통과       |
| **Week 42** ✅ | C FFI (`use c`) 헤더 직접 임포트          | • `libclang` 기반 `.h` 헤더 파서 및 `c_layout` 구조체·함수 시그니처 AST 투영<br>• `ffi { ... }` 블록, 정적/스택 NUL 문자열 최적화, MCP `avocet_query_symbol("c:...")` 연동                         | `avocet-ffi`, `avocet-mcp`                       | `use c "sqlite3.h"` 예제(버전 조회·쿼리 실행) 무래퍼 빌드·실행 통과       |
| **Week 43** ✅ | Python FFI (`use py`) & PEP 3118          | • `.pyi` 스텁 파서 및 CPython C-API(`PyObject_Vectorcall`) 프로세스 내 직결<br>• `AvocetPyBuffer` PEP 3118 제로 카피, `PyError` 자동 변환, GIL/Free-Threaded(3.13+) 대응                           | `avocet-ffi`, `avocet-mcp`, `runtime/avocet-rt`  | `normalize_with_python` NumPy 제로 카피 예제 및 `py:` 심볼 조회 통과      |
| **Week 44** ✅ | GPU 커널 아웃라이닝 & 안전 서브셋         | • MLIR `gpu.module` 아웃라이닝 및 커널 내 동적 힙 RC/문자열 금지 정적 검증(`E5010`)<br>• `gpu → nvvm → PTX/CUBIN` 및 `gpu → spirv` (Vulkan/WebGPU/MSL) 이중 코드 생성                              | `avocet-codegen-mlir`, `avocet-diag`             | `scale_add` 단일 코드에서 PTX·SPIR-V 바이너리 생성 및 `E5010` 스냅샷 통과 |
| **Week 45** ✅ | `avocet-hal` Fat Binary & 드라이버 프로빙 | • `.avocet_hal_manifest`, `.avocet_kern_ptx`/`.spv`/`.msl` 섹션 패키징<br>• `dlopen`/`LoadLibrary` 무의존 로딩, `HalBackendVTable` 8개 함수 인터페이스 구현                                        | `runtime/avocet-hal`, `avocet-codegen-mlir`      | GPU 드라이버 미설치 CPU 서버에서 크래시 없이 CPU SIMD로 정상 실행         |
| **Week 46** ✅ | `HalBuffer` 상태 머신 & 비용 기반 라우팅  | • `HostOnly`/`DeviceOnly`/`Synced`/`Unified(UMA)` 상태 전이 및 VRAM 슬랩 풀(GPU FBIP) 구현<br>• 임계치(이산 64KB / UMA 16KB) 기반 자동 라우팅, OOM 시 CPU 폴백(`--strict-gpu` 지원)                | `runtime/avocet-hal`                             | CUDA·Vulkan·Metal·CPU 폴백 통합 시나리오 및 GPU FBIP 재사용 검증          |
| **Week 47** ✅ | DLPack GPU 텐서 & HAL 관측 가능성         | • `HalBuffer` ↔ PyTorch/JAX `DLManagedTensor` GPU 제로 카피 연동<br>• `AVOCET_HAL_TRACE=1` JSON 트레이스 및 MCP `avocet_profile_hal` 병목 진단 패치 구현                                           | `avocet-ffi`, `runtime/avocet-hal`, `avocet-mcp` | `run_torch_layer` DLPack 제로 카피 통과, D2H 핑퐁 자동 탐지 패치 확인     |
| **Week 48** ✅ | **`v0.1.0-beta.3` 안정화 및 배포**        | • Phase 3 전체(AI 툴체인·WASM·FFI·GPU HAL) 통합 회귀 검증<br>• `v0.1.0-beta.3` 릴리스 배포                                                                                                         | 전체 워크스페이스                                | C/Python FFI·Fat Binary E2E 통과, `v0.1.0-beta.3` 배포 완료               |

---

### Release 7: `v0.1.0-beta.4` (Week 49 ~ Week 60 / 12주 · 3개월)

- **목표**: Phase 4A 전반 — Week 1~50의 구현 공백을 메운다([보완 계획](remediation-plan.md)). 그래서 `check`를 통과한 프로그램은 모든 실행 경로에서 같은 결과를 내고, 메모리를 빠짐없이 회수한다. 그 위에 구조적 동시성, LLVM Release 경로, 맵·클로저 값을 실행 가능하게 만든다. 이 셋은 Release 8 표준 라이브러리의 전제다.
- **배경**: 원래 Release 7(`v0.1.0-rc.1`, Week 49~60)이던 구간이다. Week 50 이후 점검에서 R1~R6 보완 스프린트가 필요해져 이 구간을 `v0.1.0-beta.4`로 바꾸고, 원래의 Week 51~60 과제는 Release 8(Week 63~72)로 옮겼다. 표의 "기존 주차"는 이전 계획의 주차다.
- **완료된 보완(Week 50 이후)**:
  - R1(정확성 긴급 수정·문서 정정)과 R2(일반 경로 메모리 회수, MEM-1~6) 완료.
  - MVS copy-on-write(MEM-7) 완료: 공유 값의 제자리 갱신이 다른 바인딩에 보이고 자기 대입이 포인터 순환을 만들던 문제를 고쳤다.
  - 변환기 실험 피드백 반영: `std.env`·`std.io`·`std.process`, 문자열 이스케이프, `i64` 최솟값 리터럴, `std.fs.write_new`·`rename_new`.
- **릴리스 게이트**:
  - "check 통과 = 실행 가능": `tests/ui/pass` 전체가 `check`와 `test`에서 같은 판정을 받는다. 의도적인 check-only 파일은 목록으로 관리한다.
  - 메모리:
    - `tests/ui/pass` 전체가 `AVOCET_STRICT_ALLOC_AUDIT=1`에서 회수 할당 0건으로 통과한다(MEM-8).
    - R2 탐침의 최대 메모리가 반복 수와 무관하게 10 MiB 이하다.
    - 컴파일된 `.avo` 바이너리에서 ASAN·LSAN·TSAN 오류가 0건이다.
  - MVS 회귀 스위트가 JIT·Debug AOT·`--release`에서 같은 출력을 낸다.
  - `docs/examples/check-only/task-scope.avo`가 `run`으로 실행되고, 취소 시 `defer` 정리가 E2E로 검증된다.
  - `--release` 바이너리가 MLIR→LLVM 경로로 생성되고(도구가 없으면 경고 후 Cranelift 폴백), Debug와 Release의 출력이 같다.

| 주차          | 핵심 주제                                    | 주요 구현 과제                                                                                                                                                                                                                                                                                   | 대상 크레이트/경로                                                                | 주간 완료 기준 (Exit Criteria)                                                                                                                                              |
| :------------ | :------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :-------------------------------------------------------------------------------- | :-------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Week 49** ✅ | `std.core`, `std.collections`, `std.arena`   | • 기본 컬렉션 메서드(`map`/`filter`/`sort`), 문자열·포매팅 API 완성<br>• 세대 인덱스 아레나 `std.arena.Pool<T>` / `Id<T>` 정식 구현 및 그래프 벤치마크                                                                                                                                           | `stdlib/std`                                                                      | 그래프·트리 아레나 테스트 통과 및 캐시 지역성 벤치마크 확보                                                                                                                 |
| **Week 50** ✅ | `std.fs`, `std.path`, `std.time`             | • 동기 파일 I/O, 경로 조작, 고해상도 타이머·Duration 구현(비동기 I/O는 Week 56)<br>• 플랫폼별 호환성 테스트(WASI는 Week 62)                                                                                                                                                                      | `stdlib/std`, `runtime/avocet-rt`                                                 | Linux/macOS/Windows 파일·시간 표준 테스트 통과                                                                                                                              |
| **Week 51** ✅ | 보완 R3-1: 언어 기능 정확성                  | • 제네릭 enum 생성자·패턴 인스턴스화(LANG-6)<br>• 크기 지정 정수 연산의 선언 폭 절단 또는 trap(LANG-7, 리터럴 범위 검사는 완료)<br>• `let` 패턴(LANG-11), 구조체 리터럴의 명시적 제네릭 인자(LANG-12), 중첩 패턴 완전성 힌트(LANG-13)<br>• 튜플 원소 대입 `t.0 = v`(LANG-15, copy-on-write 포함) | `avocet-parser`, `avocet-hir`, `avocet-mir`, `avocet-codegen-cranelift`           | `Maybe<T>` 예제 실행, `u8` 오버플로 trap 테스트, `let (a, b) = …`·`Box<str> { … }`·`t.0 = v` 회귀 테스트가 JIT·AOT에서 통과                                                 |
| **Week 52** ✅ | 보완 R3-2: 모듈과 테스트 격리                | • 단일 파일 빌드의 형제 `.avo` 모듈 해석(LANG-5)<br>• 다른 모듈의 레코드 필드 조회·코드 생성(LANG-16)<br>• 테스트 단위 컴파일: 미지원 구문이 있는 테스트만 진단으로 실패(LANG-10)<br>• `Avocet.lock` 상대 경로(TOOL-3), MCP `c::` 표기(TOOL-5)                                                   | `avocet-cli`, `avocet-hir`, `avocet-codegen-cranelift`, `avocet-mcp`              | `tests/ui/modules/main_ok.avo` check·test 통과, 형제 모듈 호출과 모듈 간 필드 읽기 E2E, 한 테스트의 실패가 다른 테스트를 막지 않음                                          |
| **Week 53** ✅ | 보완 MEM-8-1: 네이티브 Perceus 커버리지 확대 | • 중첩·원소 필드 대입, 문자열 리터럴 필드 대입, 튜플·열거형 페이로드 갱신을 네이티브 경로로 생성(copy-on-write 포함)<br>• `while` 안 `match`의 옵셔널 사슬 순회, 레코드 기본값 `??`, 리스트의 리스트 `push`<br>• 옵셔널 레코드 필드를 담는 FBIP 재사용                                           | `avocet-codegen-cranelift`, `avocet-mir`                                          | [값 독립성 픽스처](../tests/ui/pass/mvs_value_independence.avo)가 엄격 검사 통과, 결과가 JIT·Debug·Release에서 동일                                                         |
| **Week 54** ✅ | 보완 MEM-8-2: 엄격 검사 전면화               | • 힙 값을 다루는 본문이 트리 경로에 남지 않게 정리하고, 남는 형태는 `check` 진단으로 전환<br>• 모듈 간 FBIP 재사용(MEM-6 잔여, LANG-16 이후)<br>• 작업 공간 탐침의 ASAN 실행(CI-6)<br>• copy-on-write 검사 비용 측정, 루프 안 반복 검사 제거(REL-5)                                              | `avocet-codegen-cranelift`, `avocet-mir`, CI                                      | `tests/ui/pass` 전체 엄격 검사 통과(예외 목록 0~소수), CI가 엄격 검사를 기본으로 실행, CoW 검사 비용 보고. [검증 및 측정 결과](remediation-plan.md#week-54-엄격-검사와-cow) |
| **Week 55** ✅ | 보완 R4-1: task 런타임과 async 코드 생성     | • `avocet_task_spawn`/`await`/`join` C ABI와 스케줄러(스레드 풀 + 협력적 취소)(CONC-2)<br>• 코루틴 프레임·poll 코드 생성, `task.*` intrinsic 하강(CONC-1 1단계)                                                                                                                                  | `runtime/avocet-rt`, `avocet-mir`, `avocet-codegen-cranelift`                     | 네이티브 스칼라 `async fn` 호출과 `await`가 JIT·AOT에서 실행. [검증 결과](remediation-plan.md#week-55-native-async와-태스크-스케줄러)                                       |
| **Week 56** ✅ | 보완 R4-2: 구조적 동시성 완성                | • `task.scope` 취소와 `defer` 정리(CONC-1 완료)<br>• 원자적 RC 승격을 실제 `spawn`에서 실행하는 TSAN 스트레스(CONC-3)<br>• `std.fs` 비동기 I/O(CONC-4)                                                                                                                                           | `runtime/avocet-rt`, `avocet-codegen-cranelift`, `stdlib/std`, CI                 | [태스크 스코프 예제](examples/recipes/task-scope.avo) 실행, 취소 E2E 통과, `.avo` spawn 스트레스 TSAN 0건                                                                   |
| **Week 57** ✅ | 보완 R5-1: LLVM Release 경로                 | • `.ll`에서 `print`, 런타임 호출, 리스트 copy-on-write를 하강하고 LLVM `-O3`로 컴파일·링크(REL-1)<br>• 도구 부재 또는 미지원 경로에서 경고 후 Cranelift 폴백<br>• MLIR 텍스트 방출과 외부 검증으로 구현 확정(REL-3, DOC-9)                                                                       | `avocet-codegen-mlir`, `avocet-cli`                                               | [Debug·LLVM Release·폴백 출력 일치 E2E](../crates/avocet-cli/tests/release_build_e2e.rs)                                                                                    |
| **Week 58** ✅ | 보완 R5-2: 성능 재측정                       | • 복잡한 `while`의 CFG에서 경계 검사 제거 확장(REL-4)<br>• LLVM·Perceus·CoW CPU 재측정과 SIMD 실행 경로 재검증(REL-2 측정, REL-5, DOC-2, DOC-7)                                                                                                                                                  | `avocet-codegen-mlir`, `tests/benchmarks`, `docs/reports`                         | `sort_bench` 경계 검사 6/15 제거, [통합 성능 보고서](reports/week58-performance.md), 미달 3개는 Week 79 튜닝으로 이월                                                       |
| **Week 59** ✅ | 맵·클로저 값과 콜백                          | • 맵 리터럴 `{K: V}`, 함수·클로저 값, 불변 스냅숏 캡처(LANG-9 2단계)<br>• 동기 C 콜백 재진입 CoW(FFI-2), 네이티브 `py.Object`의 Perceus 해제와 호출 소유권 규칙(FFI-4)                                                                                                                           | `avocet-hir`, `avocet-mir`, `avocet-codegen-cranelift`, `avocet-ffi`, `docs/spec` | [엄격 JIT·AOT 출력, C 콜백 및 CPython 종료자 검증](../crates/avocet-cli/tests/week59_values_e2e.rs)                                                                         |
| **Week 60** ✅ | **`v0.1.0-beta.4` 안정화 및 배포**           | • 보완 항목 전체 통합 회귀(UI 전체 check/test 일치, 엄격 검사, 메모리 탐침, MVS 스위트, sanitizer)<br>• `remediation-plan.md` 진행 현황과 Known limitations 갱신, `v0.1.0-beta.4` 배포                                                                                                           | 전체 워크스페이스                                                                 | 릴리스 게이트 전체 통과, `v0.1.0-beta.4` 태그 발행. [릴리스 검증 보고서](reports/phase4a-v0.1.0-beta.4.md)                                                                  |

---

### Release 8: `v0.1.0-rc.1` (Week 61 ~ Week 72 / 12주 · 3개월)

- **목표**: Phase 4A 후반. 다음을 달성한다.
  - WebAssembly/WASI를 정식화한다.
  - 실전 프로덕션 검증용 표준 라이브러리(`stdlib`)를 완성한다.
  - LLM 콜드 스타트를 해소할 코드 변환기와 합성 데이터셋을 구축한다.
  - 전체 성능·AI 자가 치유 KPI를 검증한다.
  - 원래 Week 51~60 과제를 그대로 옮겼고, 보완 R6(WASM)을 앞에 두었다.
- **릴리스 게이트**:
  - `stdlib/std/` 핵심 10개 모듈 API 동결 및 인라인 `test`/계약 100% 커버리지
  - AI 코딩 벤치마크(100개 실전 과제)에서 실제 LLM의 1~2회 루프 자가 치유 성공률 ≥ 90%(CI-3)
  - 3개 실전 데모 앱이 Debug·Release(LLVM)·WASM(WASI)에서 같은 출력
  - [보완 계획](remediation-plan.md)의 미해결 항목 0건. REL-2 목표 달성은 Week 82까지 이월할 수 있다.
  - 모든 공개 API 변경 동결(Feature Freeze for `v0.1.0`)

| 주차          | 핵심 주제                                                       | 주요 구현 과제                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 대상 크레이트/경로                                                                 | 주간 완료 기준 (Exit Criteria)                                                                                                                                     |
| :------------ | :-------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :--------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Week 61** ✅ | 보완 R6-1: WASI와 WASM 힙 런타임                                | • 코어 모듈의 WASI Preview 1 `fd_write` 연결<br>• 리스트·문자열·열거형 런타임과 리스트·풀 copy-on-write를 WASM으로 하강(WASM-1)<br>• CI의 Wasmtime 설치·검증 실패를 잡 실패로 처리(WASM-5)                                                                                                                                                                                                                                                                                                                                     | `avocet-codegen-mlir`, `avocet-cli`, CI                                            | [힙 런타임 예제](../tests/wasm/heap_runtime.avo)의 Wasmtime과 네이티브 Debug 출력 일치, 범위 밖 리스트 접근 trap, 메모리 증가 후 기존 바이트 보존                  |
| **Week 62** ✅ | 보완 R6-2: Component Model과 WASI fs/time                       | • canonical ABI lift/lower로 정식 컴포넌트 export, WIT 시그니처 일치(WASM-3)<br>• Preview 2 stdout 연결 및 `std.fs`/`std.path`/`std.time`의 WASI 구현(WASM-4)                                                                                                                                                                                                                                                                                                                                                                  | `avocet-codegen-mlir`, `runtime/avocet-wasi`                                       | `std_fs_path_time` 5개 테스트를 Wasmtime에서 통과하고 Component API로 WIT 함수와 `wasi:cli/run` 호출. [CLI 테스트](../crates/avocet-cli/tests/wasm_cli_e2e.rs)     |
| **Week 63** ✅ | `std.json` & 직렬화 트레이트 (기존 Week 51)                     | • 컴파일 타임 타입 레이아웃으로 네이티브 `std.json.encode`/`decode<T>` 구현<br>• `Serialize`/`Deserialize` 마커 트레이트와 구조체 생성 불변식 검사 연결                                                                                                                                                                                                                                                                                                                                                                        | `stdlib/std`, `avocet-hir`, `avocet-mir`, `avocet-rt`                              | 엄격 할당 검사와 네이티브 계약·오류 테스트 통과. [JSON 파싱 벤치마크](../tests/benchmarks/README.md#json-파싱-처리량-week-63)에서 약 20 MiB/s                      |
| **Week 64** ✅ | `std.net` & `std.http` (기존 Week 52)                           | • 네이티브 TCP/TLS 소켓, HTTP/1.1·HTTP/2 클라이언트 및 서버<br>• `task.scope` 병렬 요청, 네트워크 대기 취소, `std.json` 연동                                                                                                                                                                                                                                                                                                                                                                                                   | `stdlib/std`, `avocet-hir`, `avocet-rt`                                            | [`fetch_dashboard`](examples/recipes/13-fetch-dashboard.avo) 병렬 요청과 TCP·TLS·HTTP/2 루프백, 엄격 할당 검사 통과                                                |
| **Week 65** ✅ | `std.db` & 리소스 풀링 (기존 Week 53)                           | • SQLite·PostgreSQL C 드라이버, 연결 풀과 트랜잭션, 매개변수 바인딩 SQL과 `tx.insert`<br>• C 헤더 `#include` 재귀 해석(FFI-1)                                                                                                                                                                                                                                                                                                                                                                                                  | `stdlib/std`, `avocet-ffi`, `avocet-rt`                                            | [`register_user`](examples/recipes/14-register-user.avo)와 [PostgreSQL 통합 테스트](../tests/db/postgres.avo), 중첩 헤더 상수·타입 해석 통과                       |
| **Week 66** ✅ | `std.par` & `std.tensor` 완성 (기존 Week 54)                    | • [다차원 텐서](../stdlib/std/tensor.md), 브로드캐스팅과 벡터·배치 행렬곱, CPU·CUDA DLPack<br>• 스칼라 비교·선택·형변환, CUDA 트리 합계, 연속 GPU 버퍼 재사용, [직접 방출과 MLIR 퓨전](../crates/avocet-codegen-mlir/README.md#gpu-장치-코드-방출)                                                                                                                                                                                                                                                                             | `stdlib/std`, `avocet-codegen-mlir`, `runtime/avocet-hal`, `avocet-ffi`            | [CPU SIMD·CUDA 행렬곱 벤치마크](../tests/benchmarks/README.md#텐서-행렬곱-week-66), CUDA·Vulkan 연속 커널, CPU 전용 PyTorch DLPack 검증                            |
| **Week 67**   | Python / Rust → Avocet 코드 변환기 (기존 Week 55)               | • 오픈소스 Python/Rust 코드를 관용적 Avocet(`.avo`) + 계약(`requires`/`ensures`)으로 변환하는 트랜스파일러 구축<br>• MCP 검증 루프 연계 고품질 합성 데이터셋 파이프라인 가동                                                                                                                                                                                                                                                                                                                                                   | `tools/`                                                                           | 1,000개 이상 검증 통과 `.avo` 합성 샘플 자동 생성 파이프라인 동작                                                                                                  |
| **Week 68**   | AI 자가 치유 종합 벤치마크 & 튜닝 (기존 Week 56)                | • 100개 실전 과제(CLI, 웹 API, 그래프, FFI, GPU 병렬) 대상 실제 LLM(녹화 또는 실시간) 하네스, 루프 상한 제거(CI-3)<br>• 실패 패턴 분석 후 `avocet-spec.md`·AI-JSON 패치 생성기 개선                                                                                                                                                                                                                                                                                                                                            | `tests/benchmarks`, `avocet-diag`, `docs/spec`                                     | 1~2회 루프 자가 치유 성공률 ≥ 90% 달성                                                                                                                             |
| **Week 69**   | 패키지 모듈·레지스트리·문서 생성기(`avocet doc`) (기존 Week 57) | • [패키지 내부 다중 파일 모듈과 매니페스트 공개 목록](#week-69-패키지-모듈)<br>• `avocet pkg publish`/레지스트리 인덱스 프로토콜 구현<br>• 계약·불변식·인라인 예제를 자동 추출하는 `avocet doc` (`llms.txt` 출력 포함) 구현<br>• `stdlib/std` 선언 전용 `.avo` 소스(STD-1), CLI 증분 캐시 연결(TOOL-2), LSP 기능별 테스트(TOOL-4)                                                                                                                                                                                              | `avocet-pkg`, `avocet-hir`, `avocet-cli`, `avocet-lsp`, `avocet-mcp`, `stdlib/std` | 패키지 모듈의 공개·비공개 및 이름 충돌 검증, Debug·Release 실행 결과 일치, 표준 라이브러리 전체 HTML + `llms.txt` 문서 자동 생성 확인, 두 번째 `build`가 캐시 사용 |
| **Week 70**   | 보안·메모리·퍼징 종합 감사 (기존 Week 58)                       | • 컴파일러 프론트엔드/MIR/FFI/HAL 전 계층 퍼징 및 메모리 안전성 감사<br>• 계약 위반·Aliasing·MVS copy-on-write·FFI Pinning 경계 취약점 점검<br>• FFI·GPU E2E를 의존성을 갖춘 CI 잡으로 실행하고 건너뛴 테스트 수 보고(CI-1), 교차 링크 필수화(CI-2), 프로토타입 대조 확장(CI-4), 스냅샷 게이트 문구 정리(CI-5), 쓰기 가능 PEP 3118 버퍼와 3.13t(FFI-3)<br>• Cranelift 업그레이드 또는 JIT 코드·데이터 배치 수정으로 ASAN에서 `ui_jit_tests`를 통과시키고, `aot_build_tests`를 ASAN 런타임으로 링크해 ASAN 잡에 다시 포함(CI-7) | 전체 워크스페이스, `tests`, CI                                                     | Critical/High 버그 0건, ASAN/TSAN 전수 통과, 릴리스 QA에서 건너뛴 E2E 0건                                                                                          |
| **Week 71**   | Feature Freeze & RC 후보 통합 테스트 (기존 Week 59)             | • `v0.1.0` 공개 기능 동결(Feature Freeze) 선언<br>• 3개 실전 데모 앱(고속 웹 서버, 데이터/NumPy 파이프라인, GPU 연산 앱) 빌드·검증                                                                                                                                                                                                                                                                                                                                                                                             | 전체 워크스페이스                                                                  | 3개 실전 앱 Debug/Release(LLVM)/WASM 빌드, 출력 일치 및 장기 안정성 통과                                                                                           |
| **Week 72**   | **`v0.1.0-rc.1` 릴리스 후보 배포** (기존 Week 60)               | • RC 릴리스 노트, 설치 스크립트(Homebrew/Cargo/WinGet), 공식 `avocet-spec.md` v1.0 초안 공개<br>• 외부 얼리어답터 피드백 수집 시작                                                                                                                                                                                                                                                                                                                                                                                             | 전체 워크스페이스, `docs`                                                          | `v0.1.0-rc.1` 태그 발행 및 전 플랫폼 인스톨러 배포 완료                                                                                                            |

#### Week 69 패키지 모듈

- 진입 파일과 `[package].exports`에 명시된 파일에서 시작해 같은 패키지의 `use`를 해석한다. 기존 진입 모듈은 패키지 이름으로 가져올 수 있고, 외부 패키지에서 가져올 수 있는 하위 모듈은 공개 목록으로 제한한다. [한국어 명세](spec/avocet-spec.ko.md#패키지-모듈과-공개-범위)
- `use pricing.amounts`의 첫 이름이 의존 패키지와 일치하면 `pricing`의 공개 목록에서만 `amounts`를 해석한다. 로컬 `pricing/amounts.avo`가 있어도 비공개 모듈과 존재하지 않는 모듈은 각각의 이유를 진단한다. 의존 패키지 이름이 일치하지 않는 경우에는 로컬 파일을 가져올 수 있음을 검증한다.
- 앱과 라이브러리를 각각 여러 `.avo` 파일로 나눈 예제로 `check`, `run`, `test`, 네이티브 Debug·Release `build`를 검증한다. 진입 파일에서 참조하지 않는 공개 모듈도 외부에서 가져올 수 있고, 공개 목록을 생략한 기존 패키지의 진입 모듈을 계속 사용할 수 있어야 한다. LSP와 MCP에서도 같은 import 대상과 접근 결과를 확인한다.

---

### Release 9: `v0.1.0` 공식 오픈소스 공개 (Week 73 ~ Week 84 / 12주 · 3개월)

- **목표**: Phase 4 완료 — Avocet으로 작성한 Avocet 컴파일러 **셀프 호스팅(Bootstrap Stage 1 → Stage 2 비트 동일성 검증)** 달성, RC 피드백 반영 및 `v0.1.0` 공식 오픈소스 런칭. 원래 Week 61~72 과제를 12주 뒤로 옮겼다.
- **릴리스 게이트**:
  - 셀프 호스팅 부트스트랩: `Stage 1 (Rust 빌드 avocetc)` → `Stage 2 (Avocet 빌드 avocetc)` → `Stage 3` **Stage 2 == Stage 3 바이너리 결정적 일치**
  - RC 접수 치명·주요 이슈 0건
  - CPU 벤치마크 C(`-O3`) 대비 90~100% 목표 달성 또는 미달 사유 공개(REL-2)
  - 공식 웹사이트·튜토리얼·`llms.txt`·VS Code/Cursor 확장·오픈소스 라이선스(Apache-2.0 OR MIT) 공개 완료

| 주차        | 핵심 주제                                                           | 주요 구현 과제                                                                                                                        | 대상 크레이트/경로                    | 주간 완료 기준 (Exit Criteria)                                      |
| :---------- | :------------------------------------------------------------------ | :------------------------------------------------------------------------------------------------------------------------------------ | :------------------------------------ | :------------------------------------------------------------------ |
| **Week 73** | 셀프 호스팅 부트스트랩 설계 & 진단/렉서 포팅 (기존 Week 61)         | • `avocet-diag`, `avocet-lexer`를 Avocet(`.avo`)으로 포팅 및 기존 UI 스냅샷 대조                                                      | `compiler/` (Avocet 셀프 호스팅)      | Avocet 작성 렉서·AI-JSON 포매터가 Rust 버전과 출력 100% 일치        |
| **Week 74** | 셀프 호스팅 파서 & AST 포팅 (기존 Week 62)                          | • 에러 복구 Pratt 파서 및 전체 EBNF AST를 `.avo`로 구현                                                                               | `compiler/`                           | 전체 UI 테스트 파일(250+건) AST 덤프 100% 일치                      |
| **Week 75** | 셀프 호스팅 HIR & 타입 체커 포팅 (기존 Week 63)                     | • 심볼 테이블, 타입 추론, 제네릭, `match` 완전성 검사 `.avo` 포팅                                                                     | `compiler/`                           | 타입 검사 및 `E4xxx` 진단 스냅샷 100% 일치                          |
| **Week 76** | 셀프 호스팅 MIR & Perceus 패스 포팅 (기존 Week 64)                  | • MVS 배타적 접근(`E2041`), copy-on-write(`make_unique`), 정확 수명 분석, 빌림 추론, FBIP 재사용 분석 `.avo` 포팅                     | `compiler/`                           | MIR 덤프 및 Perceus 재사용 최적화 비율 Rust 버전과 동등             |
| **Week 77** | 셀프 호스팅 코드 생성 & CLI/MCP 연결 (기존 Week 65)                 | • C FFI를 통한 Cranelift/MLIR/LLVM 바인딩 연결 및 `avocet` CLI·MCP 서버 포팅                                                          | `compiler/`, `avocet-ffi`             | Stage 1(Rust 빌드)으로 Stage 2(Avocet 작성) 컴파일러 최초 빌드 성공 |
| **Week 78** | 3단계 부트스트랩 결정성 검증 (기존 Week 66)                         | • Stage 2로 Stage 3를 컴파일해 바이너리 해시 일치(Reproducible Build) 검증<br>• 셀프 호스팅 컴파일러 빌드 속도·메모리 사용량 튜닝     | `compiler/`, CI                       | `sha256(Stage2) == sha256(Stage3)` CI 자동 검증 통과                |
| **Week 79** | `v0.1.0-rc.1` 커뮤니티 피드백, 버그 수정 & 성능 튜닝 (기존 Week 67) | • 외부 테스터 리포트 이슈 분류·수정 및 에러 메시지·자동 패치 정밀도 보완<br>• Week 58 재측정에서 미달한 CPU 벤치마크 튜닝(REL-2 달성) | 전체 워크스페이스, `tests/benchmarks` | RC Blocker/Critical 이슈 100% 해결, 튜닝 결과 재측정                |
| **Week 80** | 공식 문서·튜토리얼·AI 컨텍스트 확정 (기존 Week 68)                  | • Avocet 공식 가이드북, 마이그레이션 가이드(Python/Rust/C→Avocet), `avocet-spec.md` v1.0 및 `llms.txt` 최종 확정                      | `docs/`                               | 문서 내 모든 `.avo` 코드 블록 `avocet test` 자동 검증 통과          |
| **Week 81** | 배포 인프라·패키지 채널 리허설 (기존 Week 69)                       | • GitHub Releases, Homebrew, WinGet, Cargo, Docker 이미지, VS Code/Cursor 마켓플레이스 배포 리허설                                    | CI / 배포 파이프라인                  | 3대 OS(Linux/macOS/Windows) 클린 환경 원커맨드 설치·실행 검증       |
| **Week 82** | 최종 성능·AI 벤치마크 리포트 확정 (기존 Week 70)                    | • C(`-O3`)/Rust/Python 대비 CPU·WASM·GPU 최종 벤치마크 측정<br>• AI 에이전트 자가 치유율 공식 벤치마크 리포트 공개 준비               | `tests/benchmarks`, `docs/`           | 모든 핵심 KPI 목표 달성 확인(REL-2 포함) 및 재현 스크립트 공개      |
| **Week 83** | 최종 릴리스 동결(Hard Freeze) & 보안 서명 (기존 Week 71)            | • 코드 동결, 공급망 보안(SBOM, SHA256 체크섬, 바이너리 서명), 라이선스(Apache-2.0 OR MIT) 최종 감사                                   | 전체 워크스페이스                     | 서명된 최종 릴리스 후보 아티팩트 검증 완료                          |
| **Week 84** | **`v0.1.0` 공식 오픈소스 런칭** (기존 Week 72)                      | • `v0.1.0` 태그 발행 및 전 채널 배포<br>• 공식 발표, 합성 데이터셋·벤치마크·로드맵(`v0.2.0` 기획) 공개                                | 전체 프로젝트                         | **`Avocet v0.1.0` 공식 오픈소스 공개 완료**                         |

---

### 보완 항목 배치표

[보완 계획](remediation-plan.md)에서 아직 처리하지 않은 항목과 Week 50 이후에 새로 발견한 항목을 배치한 주차다.

| 항목                                    | 주차         | 항목                          | 주차    |
| :-------------------------------------- | :----------- | :---------------------------- | :------ |
| LANG-6/7/11/12/13/15                    | Week 51      | REL-1, REL-3, DOC-9           | Week 57 |
| LANG-5/10/16, TOOL-3/5                  | Week 52      | REL-2(측정)/4, DOC-2/7 재검증 | Week 58 |
| MEM-8 (형태 확대)                       | Week 53      | LANG-9 2단계, FFI-2, FFI-4    | Week 59 |
| MEM-8 (전면화), MEM-6 잔여, CI-6, REL-5 | Week 54      | WASM-1/5                      | Week 61 |
| CONC-1/2                                | Week 55      | WASM-3/4                      | Week 62 |
| CONC-1 완료, CONC-3/4                   | Week 56      | FFI-1                         | Week 65 |
| GPU-2/3/4/5                             | Week 66      | CI-3                          | Week 68 |
| STD-1, TOOL-2/4                         | Week 69      | CI-1/2/4/5/7, FFI-3           | Week 70 |
| REL-2(달성)                             | Week 79 ~ 82 |                               |         |

---

## 4. 주간 운영 리듬 및 품질 게이트

1. **매주 금요일 마일스톤 체크포인트**:
   - 해당 주차의 `Exit Criteria` 충족 여부를 `cargo nextest run` + `insta` 스냅샷 + 벤치마크 스크립트로 자동 판정합니다.
   - 미달 시 다음 주 신규 과제 착수 전에 Blocker를 해소하거나 릴리스 묶음 내 잔여 주차에 리밸런싱합니다(단, 릴리스 게이트 기준은 하향하지 않습니다).
2. **Diagnostic-First 원칙 유지**:
   - 모든 새 검사 규칙은 구현 전에 `tests/ui/*.avo`와 기대 AI-JSON 스냅샷을 먼저 커밋합니다.
3. **실행 증거 (Week 51부터)**:
   - 주차 완료 기준마다 컴파일된 `.avo` 프로그램을 Debug·Release로 실행해 출력을 비교하는 테스트를 최소 1개 둡니다. MIR 덤프, MLIR 텍스트, 런타임 단위 테스트만으로 완료를 선언하지 않습니다.
   - 새 기능의 UI 픽스처는 `AVOCET_STRICT_ALLOC_AUDIT=1`을 통과해야 합니다. 의존성 부재로 건너뛴 E2E 수는 CI 요약에 보고합니다.
4. **단일 진실 공급원 동기화**:
   - 문법·표준 라이브러리·진단 코드 변경이 포함된 주간 PR은 반드시 `docs/spec/avocet-spec.md`와 `docs/spec/avocet-spec.ko.md`를 함께 갱신해야 머지됩니다.
