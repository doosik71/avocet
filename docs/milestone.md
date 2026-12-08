# Avocet (`.avo`) 주간 개발 마일스톤 및 버전 배포 계획

본 문서는 Avocet 언어의 전체 18개월(**총 72주**) 로드맵을 **1주(Week) 단위의 실행 과제**로 분해하고, **한 달 이상(6~12주, 1.5~3개월) 묶음의 버전 배포 계획(Release Train)**을 정의합니다.

---

Week 1~50의 실제 구현 범위와 미달 게이트는 [보완 계획](remediation-plan.md)과 릴리스 QA 보고서에 기록합니다. 아래 표의 완료 기준은 주차별 목표입니다.

Week 51 전에 R2(일반 경로 메모리 회수·누수 검증)와 R3(언어 기능 공백)을 순서대로 배치합니다. 기존 주차 번호를 기준으로 R4는 Week 52, R5는 Week 54, R6은 Week 59 직전에 배치합니다. [보완 스프린트와 일정 영향](remediation-plan.md#62-보완-스프린트)

## 1. 버전 부여 및 배포 원칙 (Versioning & Release Train)

### 1.1. 버전 체계 (SemVer 2.0.0)

- **단위**: 주간 개발은 매주 완료 기준(Weekly Exit Criteria)을 검증하되, **버전 태깅 및 배포는 최소 6주(1.5개월) ~ 최대 12주(3개월) 묶음**으로 수행합니다.
- **버전 진행 단계**:
  - `v0.1.0-alpha.1` ~ `v0.1.0-alpha.3`: 내부·얼리어답터 검증용 알파 릴리스 (문법·IR·AI-JSON 스키마 변경 가능)
  - `v0.1.0-beta.1` ~ `v0.1.0-beta.3`: 네이티브 빌드·AI 툴체인·FFI·GPU 기능 완성 베타 릴리스 (핵심 문법 동결)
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

## 2. 전체 버전 배포 로드맵 요약 (8개 릴리스 묶음 / 총 72주)

| 릴리스 버전 | 기간 (주차) | 묶음 길이 | 대응 Phase | 핵심 마일스톤 | 주요 배포 산출물 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`v0.1.0-alpha.1`** | Week 1 ~ 6 | 6주 (1.5개월) | Phase 1A | End-to-End 수직 슬라이스 & 프로토타입 검증 | `avocet check`/`test`/`mcp` 초안, `avocet_proto.py` 회귀 기준 |
| **`v0.1.0-alpha.2`** | Week 7 ~ 12 | 6주 (1.5개월) | Phase 1B | RFC 명세 동결 & 완전한 프론트엔드·포매터 | 전체 EBNF 파서·AST, 에러 복구, `avocet fmt` 초안 |
| **`v0.1.0-alpha.3`** | Week 13 ~ 22 | 10주 (2.5개월) | Phase 2A | 정적 타입 체커 & Perceus 메모리 관리 완성 | 타입 추론·완전성 검사, MVS/Perceus MIR, `avocet-rt` |
| **`v0.1.0-beta.1`** | Week 23 ~ 32 | 10주 (2.5개월) | Phase 2B | 네이티브 AOT, 구조적 동시성 & 코어 MLIR/LLVM | Cranelift AOT, `task.scope`, MLIR→LLVM CPU Release |
| **`v0.1.0-beta.2`** | Week 33 ~ 40 | 8주 (2개월) | Phase 3A | AI-Native 툴체인 완성, SIMD & WASM/ARM64 | 풀 스펙 `avocet mcp`/`lsp`, VS Code 확장, WASI 0.2 WIT |
| **`v0.1.0-beta.3`** | Week 41 ~ 48 | 8주 (2개월) | Phase 3B | 제로 코스트 C/Python FFI & GPU/Avocet HAL | `use c`/`use py` FFI, `std.par` GPU, Fat Binary + HAL |
| **`v0.1.0-rc.1`** | Week 49 ~ 60 | 12주 (3개월) | Phase 4A | 표준 라이브러리(`stdlib`) & 생태계 도구 완성 | `std.*` 핵심 모듈, Python/Rust→Avocet 변환기, KPI 검증 |
| **`v0.1.0`** | Week 61 ~ 72 | 12주 (3개월) | Phase 4B | 컴파일러 셀프 호스팅 & 공식 오픈소스 런칭 | Avocet 셀프 호스팅 컴파일러, 공식 문서·패키지 생태계 공개 |

---

## 3. 릴리스별 1주 단위 상세 개발 계획

---

### Release 1: `v0.1.0-alpha.1` (Week 1 ~ Week 6 / 6주 · 1.5개월)

- **목표**: `avocet test`와 `avocet mcp`가 Cranelift JIT로 실제 동작하는 최소 수직 슬라이스 완성 및 Python 프로토타입(`avocet_proto.py`)과의 진단 결과 100% 정합성 확보
- **릴리스 게이트**:
  - `avocet test bank_ok.avo` 50ms 이내 네이티브 JIT 통과
  - 외부 AI 에이전트 MCP 자가 치유 루프(`avocet_check` → `avocet_apply_patch` → `avocet_run_tests`) 2회 이내 완주 및 가상 버퍼 응답 10ms 미만
  - AI-JSON v1.0 스키마 유효성 검증 100% 통과

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 1** | 기반 구축 & 핵심 프론트엔드 | • Cargo Workspace·CI(`cargo-nextest`, `insta`, `sccache`) 셋업<br>• `avocet-diag`: AI-JSON v1.0 스키마, `Span`, `E1xxx` 정의<br>• `avocet-lexer`/`parser`: `fn`, `let`/`mut`, `if`, `return`, `requires`/`ensures`, `test`, `assert` 구현 | `Cargo.toml`, `avocet-diag`, `avocet-lexer`, `avocet-parser` | `bank_ok.avo` 등 20개 UI 테스트 파일 파싱 통과, 문법 오류 시 패닉 없이 `E1xxx` AI-JSON 출력 |
| **Week 2** | 정적 분석 & MVS 배타적 접근 | • `avocet-hir`: 심볼 테이블, 함수 경계 타입 검사, 지역 변수 타입 추론<br>• `avocet-mir`: 배타적 가변 접근(`E2041`)·불변 변수 수정(`E2042`) 검사<br>• `avocet-diag`: `E2041`/`E2042` AST 자동 수정 패치(`edits`) 생성 | `avocet-hir`, `avocet-mir`, `avocet-diag`, `tests/ui` | `transfer(acc, acc, 300)`에서 `primary`+`conflict` 스팬 및 `.clone()` 패치 정확 출력, 스냅샷 100% 통과 |
| **Week 3** | Cranelift JIT 실행 & 계약 검증 | • `avocet-codegen-cranelift`: 정수·불리언·조건문·함수 호출·`mut` 포인터 전달 JIT<br>• `requires`/`old(...)`/`ensures` 런타임 단언 코드 생성<br>• `avocet-cli`: `avocet check`, `avocet test` 명령 연결 | `avocet-codegen-cranelift`, `avocet-cli` | `avocet test bank_ok.avo` 50ms 이내 JIT 통과, 계약 위반 시 `E3012`/`E3013` AI-JSON 출력 |
| **Week 4** | 내장 MCP 서버 & AI 루프 실증 | • `salsa` 기반 메모리 내 가상 버퍼 검증 파이프라인 연결<br>• `avocet-mcp`: stdio 전송, `avocet_check`, `avocet_apply_patch`, `avocet_run_tests`, `avocet://spec/compact` (`include_str!`) 구현<br>• Cursor / Claude Code 연동 실전 바이브 코딩 검증 | `avocet-mcp`, `avocet-cli` | MCP 자가 치유 루프 2회 이내 완주, 가상 버퍼 검사 10ms 미만 달성 |
| **Week 5** | Phase 0 프로토타입 회귀 대조 & 확장 | • `tools/proto-py/avocet_proto.py` 배치 및 Rust 컴파일러 출력과 자동 회귀 비교 스크립트 작성<br>• `const` 컴파일 타임 상수, 부동소수(`f32`/`f64`), 명시적 형변환(`f64(x)`), 문자열 리터럴/보간 지원 추가 | `tools/proto-py`, `avocet-lexer`, `avocet-parser`, `avocet-hir` | Python 프로토타입 3대 데모 및 신규 상수·형변환 UI 테스트 40건 통과 |
| **Week 6** | **`v0.1.0-alpha.1` 안정화 및 배포** | • 금지 패턴(`;`, `::`, `&&`, `\|\|`,`!`,`null`) 전용`E1xxx` 진단 및 패치 보강<br>• 크로스 플랫폼 CI 바이너리 패키징 및 `v0.1.0-alpha.1` 태그 발행 | 전체 워크스페이스, `docs/spec` | CI 그린, `v0.1.0-alpha.1` 바이너리·`avocet-spec.md`·릴리스 노트 배포 완료 |

---

### Release 2: `v0.1.0-alpha.2` (Week 7 ~ Week 12 / 6주 · 1.5개월)

- **목표**: Phase 1 완료 — EBNF 전체 문법(구조체·불변식·열거형·트레이트·제네릭·`match`·`Option`/`Result`·`defer`·비동기 구문) 파싱 및 에러 복구 완성, 언어 명세 RFC 1차 동결
- **릴리스 게이트**:
  - `docs/spec/grammar-ebnf.md` 전체 문법 100% 파싱 및 AST 생성
  - UI 스냅샷 테스트 100건 이상 및 `proptest` 파서 퍼징 0 크래시
  - `avocet fmt` 정규 포매터(One Obvious Way) 동작

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 7** | 구조체·불변식·열거형 프론트엔드 | • `struct` 필드 기본값 및 `invariant` 절 파싱·AST/HIR 모델링<br>• `enum`(튜플형/구조체형 베리언트), `StructLit`, 필드 접근(`.`) 구현 | `avocet-parser`, `avocet-hir` | `Temperature`/`ConfigError` 스펙 예제 파싱 및 HIR 검증 통과 |
| **Week 8** | 트레이트·구현·제네릭 & 모듈 경로 | • `trait`, `impl [Path for] Type`, 제네릭 파라미터(`<T>`)·인자 파싱<br>• `use Path [as IDENT]` 모듈 임포트 및 `.` 경로 해석 체계 구축 | `avocet-parser`, `avocet-hir` | 멀티 파일 모듈 임포트 및 `Printable for Temperature` 해석 통과 |
| **Week 9** | 컬렉션·Optional/Result·연산자 | • `[T]` 리스트, `{K: V}` 맵, `(A, B)` 튜플, `T?` 축약 문법, 람다(`\|x\| ...`) 구현<br>• `?` 전파, `??` 기본값, `match` 표현식·패턴 가드(`if`) 파싱 | `avocet-lexer`, `avocet-parser`, `avocet-hir` | `load_config` 에러 전파 및 컬렉션 리터럴 예제 파싱·HIR 변환 통과 |
| **Week 10** | 제어 흐름·`defer`·비동기 구문 | • `while`, `for ... in ...`, `defer` 구문 및 `async fn`/`await` 구문 파싱<br>• 구문 오류 다중 복구(Error Recovery) 고도화 및 동기화 토큰 테이블 완성 | `avocet-parser`, `avocet-diag` | 깨진 `.avo` 파일 30종에서 패닉 0건, 다중 `E1xxx` 진단 스냅샷 통과 |
| **Week 11** | 정규 포매터(`avocet fmt`) & 퍼징 | • AST 기반 멱등 포매터(`avocet fmt`) 구현<br>• `proptest` 기반 렉서·파서 랜덤 입력 퍼징 테스트 CI 통합 | `avocet-cli`, `avocet-parser`, `tests/ui` | `fmt(fmt(src)) == fmt(src)` 100% 만족, 퍼징 10만 케이스 크래시 0건 |
| **Week 12** | **`v0.1.0-alpha.2` RFC 동결 및 배포** | • RFC-0001~0005 및 EBNF 문법 1차 동결(Phase 1 종료 리뷰)<br>• `avocet-spec.md` 동기화 및 `v0.1.0-alpha.2` 릴리스 배포 | `docs/rfcs`, `docs/spec`, 전체 | UI 테스트 100+건 통과, `v0.1.0-alpha.2` 태그 및 릴리스 아티팩트 배포 |

---

### Release 3: `v0.1.0-alpha.3` (Week 13 ~ Week 22 / 10주 · 2.5개월)

- **목표**: Phase 2 전반 — 완전한 정적 타입 체커와 MVS + Perceus 정밀 메모리 관리(정확 수명 분석, 빌림 추론, FBIP 제자리 재사용, 64비트 헤더 `avocet-rt`) 완성
- **릴리스 게이트**:
  - `match` 완전성 검사, 제네릭 단형화(Monomorphization), 트레잇 해석 및 `E4xxx` 타입 진단 완성
  - Perceus FBIP(`drop_reuse` + `alloc_at`)로 불변 구조체 갱신 시 `malloc`/`free` 0회 검증
  - 힙 누수 0건(ASAN/Valgrind 검증) 및 대용량 트리 지연 해제(Deferred Drop) 스택 오버플로 0건

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 13** | 정적 타입 체커 코어 | • 제약 기반 타입 추론(양방향 타입 검사), 암묵적 숫자 형변환 금지(`E4xxx`)<br>• `Option<T>`/`Result<T, E>`와 `?`/`??` 타입 규칙 검증 | `avocet-hir`, `avocet-diag` | 타입 불일치 시 정확한 기대/실제 타입과 변환 패치 AI-JSON 출력 |
| **Week 14** | 제네릭·트레잇 해석 & `match` 완전성 | • 제네릭 타입 인자 추론 및 트레잇 바운드 검사<br>• `enum`/패턴 `match` 완전성 검사(Exhaustiveness & Reachability) | `avocet-hir`, `avocet-diag` | 누락된 `enum` 분기 자동 생성 패치(`safe_auto_apply`) 스냅샷 통과 |
| **Week 15** | HIR → MIR 하강 & `defer`/계약 통합 | • 제어 흐름 그래프(CFG) 기반 MIR 빌더 구축<br>• `defer` LIFO 해제 경로(정상 반환 및 `?` 조기 반환 포함) 및 `invariant` 삽입 | `avocet-mir` | 모든 분기에서 `defer` 및 `invariant` 검증 MIR 그래프 덤프 스냅샷 통과 |
| **Week 16** | MVS 2급 참조 규칙 & Aliasing 고도화 | • 구조체 필드·반환값에 참조 저장/탈출 원천 차단 검사<br>• 필드 단위·배열 인덱스 경로 기반 정밀 배타적 가변 접근(`E2041`) 확장 | `avocet-mir`, `avocet-diag` | 복합 구조체 Aliasing 테스트 25건 100% 정확 탐지 |
| **Week 17** | `avocet-rt` 64비트 객체 헤더 & 힙 할당기 | • 8바이트 단일 헤더(`ref_count` 60b, `kind` 2b, `flags` 2b) 레이아웃 구현<br>• 스레드 로컬 비원자적 RC(`kind=00`) 및 정적 상수(`kind=10`) 경로 구현 | `runtime/avocet-rt` | 단위 테스트에서 비원자적 `dup`/`drop` 및 헤더 비트 조작 100% 통과 |
| **Week 18** | Perceus 정확 수명 분석 & 빌림 추론 | • 마지막 사용 직후 `drop` 삽입(Exact Liveness) MIR 패스 구현<br>• 읽기 전용 매개변수 기본 빌림(Borrowing Inference) 및 탈출 지점 `dup` 삽입 | `avocet-mir` | 읽기 전용 함수 호출 시 생성되는 RC 명령 수 0건 확인 |
| **Week 19** | Perceus 재사용 분석(FBIP) & RC 상쇄 | • `drop_reuse(old)` + `alloc_at(token, T)` 매칭 및 제자리 덮어쓰기(Fast Path) / CoW(Slow Path) 생성<br>• 연속 `dup`/`drop` 소거(RC Elision) 패스 구현 | `avocet-mir` | `increment_head(Node)` 예제에서 `rc==1` 시 `malloc`/`free` 0회 검증 |
| **Week 20** | 탈출 분석(스택 승격) & 지연 해제 | • 비탈출 로컬 구조체·소형 배열 스택 승격(Escape Analysis) 패스<br>• `avocet-rt` 스레드 로컬 프리리스트 기반 지연 해제(Deferred Drop) 구현 | `avocet-mir`, `runtime/avocet-rt` | 깊이 100만 연결 리스트 해제 시 스택 오버플로 0건, 스택 승격 시 RC 0건 |
| **Week 21** | Cranelift 백엔드 Perceus·컬렉션 연동 | • Cranelift 코드 생성기에 구조체·열거형·슬라이스·문자열·`avocet-rt` 호출 연결<br>• 제네릭 단형화 파이프라인 연동 | `avocet-codegen-cranelift`, `runtime/avocet-rt` | 복합 예제(`Temperature`, `Node` FBIP, `load_config`) 네이티브 실행 통과 |
| **Week 22** | **`v0.1.0-alpha.3` 메모리 안정화 및 배포** | • ASAN/LSAN 기반 메모리 누수·UAF 전수 감사<br>• Perceus 성능 프로파일링 리포트 작성 및 `v0.1.0-alpha.3` 배포 | `avocet-mir`, `avocet-rt`, `tests` | 메모리 누수 0건, UI 테스트 200+건 통과, `v0.1.0-alpha.3` 태그 발행 |

---

### Release 4: `v0.1.0-beta.1` (Week 23 ~ Week 32 / 10주 · 2.5개월)

- **목표**: Phase 2 완료 — Cranelift AOT 네이티브 실행 파일 생성, 구조적 동시성(`task.scope`/`async`) 및 스레드 원자적 RC 승격, MLIR `avocet` 다이얼렉트 → LLVM CPU Release 백엔드(C `-O3` 대비 90~100% 성능) 달성
- **릴리스 게이트**:
  - `avocet build`(Debug/Cranelift, 1만 줄 증분 100ms 미만) 및 `avocet build --release`(MLIR→LLVM) 양쪽 경로 완성
  - 핵심 CPU 벤치마크에서 C(`-O3`) 대비 90~100% 실행 속도 달성
  - `task.scope` 동시성 테스트에서 데이터 레이스 0건(TSAN 검증)

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 23** | Cranelift AOT 오브젝트 & 링커 통합 | • `cranelift-object` 기반 `.o` 오브젝트 생성 및 `avocet-rt` 정적 링크<br>• `avocet build` / `avocet run` 독립 네이티브 바이너리 출력 | `avocet-codegen-cranelift`, `avocet-cli` | Linux/macOS/Windows에서 독립 실행 파일 생성 및 실행 통과 |
| **Week 24** | 증분 컴파일 캐시(`salsa`) 최적화 | • 파일/모듈 단위 `salsa` 쿼리 세분화 및 변경 함수 단위 재컴파일<br>• 1만 줄 합성 프로젝트 증분 빌드 벤치마크 구축 | `avocet-hir`, `avocet-mir`, `tests/benchmarks` | 1만 줄 기준 단일 함수 수정 증분 빌드 100ms 미만 달성 |
| **Week 25** | `async`/`await` 상태 머신 & `task.scope` | • `async fn` 코루틴 상태 머신 하강 및 `task.scope` 구조적 동시성 스케줄러 구현<br>• 스코프 탈출 고아 태스크 컴파일 타임 차단 및 취소 전파 | `avocet-mir`, `runtime/avocet-rt` | `fetch_pair`·`timeout` 병렬 테스트 및 취소 시 `defer` 정리 통과 |
| **Week 26** | 멀티스레드 원자적 RC 자동 승격 | • `s.spawn` 경계 통과 객체 트리의 헤더 `kind` 비트 `00 → 01`(원자적) 승격 함수 생성<br>• `std.arena.Pool<T>` / `Id<T>` 순환 자료구조 프로토타입 구현 | `avocet-mir`, `runtime/avocet-rt`, `stdlib` | TSAN 활성화 멀티스레드 스트레스 테스트 데이터 레이스 0건 |
| **Week 27** | `avocet-codegen-mlir` 활성화 & `avocet` 다이얼렉트 | • MLIR 텍스트 방출 및 외부 `mlir-opt` 검증 경로<br>• 전용 `avocet` MLIR 다이얼렉트(`avocet.dup`, `drop_reuse`, `alloc_at`, `assume`, `assert`) 정의 | `avocet-codegen-mlir`, `Cargo.toml` | MIR → `avocet` MLIR 텍스트 IR 방출 및 `mlir-opt` 검증 통과 |
| **Week 28** | MLIR 계약 기반 최적화 & `scf`/`memref` 하강 | • `avocet.assume` 범위 전파를 통한 배열 경계 검사 제거 패스<br>• `avocet` 다이얼렉트 → `scf` + `memref` + `arith` 점진적 하강 | `avocet-codegen-mlir` | 계약 조건이 있는 루프에서 경계 검사 분기 100% 제거 확인 |
| **Week 29** | MLIR → LLVM IR & `noalias` 네이티브 방출 | • MVS 규칙 기반 함수 매개변수 `noalias` 속성 자동 부여<br>• `memref`/`scf` → `llvm` 다이얼렉트 → LLVM `-O3` 오브젝트 방출(`avocet build --release`) | `avocet-codegen-mlir`, `avocet-cli` | Release 모드 네이티브 바이너리 생성 및 전 기능 테스트 통과 |
| **Week 30** | 패키지 매니저(`avocet pkg`) & 매니페스트 초안 | • `Avocet.toml` 프로젝트 매니페스트 및 잠금 파일(`Avocet.lock`) 스키마 구현<br>• 로컬/Git 의존성 해석 및 워크스페이스 빌드 연결 | `avocet-cli` | 멀티 패키지 프로젝트 `avocet build` / `avocet test` 정상 동작 |
| **Week 31** | Phase 2 성능 벤치마크 & 튜닝 | • C(`-O3`)/Rust 대비 CPU 핵심 벤치마크(정렬, 트리 갱신, 수치 루프, 파싱) 측정<br>• 핫 루프 인라이닝·스택 승격·FBIP 비율 튜닝 | `tests/benchmarks`, `avocet-mir`, `avocet-codegen-mlir` | 핵심 CPU 벤치마크 C(`-O3`) 대비 90~100% 수준 달성 |
| **Week 32** | **`v0.1.0-beta.1` 안정화 및 배포** | • Phase 2 종료 QA, 크로스 플랫폼 Release 빌드 패키징<br>• `v0.1.0-beta.1` 태그 발행 및 벤치마크 리포트 공개 | 전체 워크스페이스 | 모든 Debug/Release 테스트 및 성능 KPI 통과, `v0.1.0-beta.1` 배포 |

---

### Release 5: `v0.1.0-beta.2` (Week 33 ~ Week 40 / 8주 · 2개월)

- **목표**: Phase 3 전반 — AI-Native 툴체인(`avocet mcp` 풀 스펙 + `avocet lsp` + IDE 확장) 완성, MLIR SIMD 자동 벡터화 및 WASM(WASI 0.2 Component/WIT)·ARM64/RISC-V 이식성 확보
- **릴리스 게이트**:
  - `avocet mcp` 전체 도구(`avocet_check`, `avocet_apply_patch`, `avocet_query_symbol`, `avocet_run_tests`, `avocet_slice_context`) 및 3대 리소스 + 가드레일(`W9001`, `escalation_recommended`) 완비
  - VS Code/Cursor 확장 마켓플레이스 프리뷰 패키지 빌드
  - `wasm32-wasip2` WASM Component + WIT 자동 생성 및 JS/Python 호스트 호출 성공

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 33** | MCP 심볼 조회 & 컨텍스트 슬라이싱 | • `avocet_query_symbol`(시그니처·계약·불변식·용례 반환) 구현<br>• `avocet_slice_context`(호출 그래프 기반 최소 의존성 토큰 예산 추출) 구현 | `avocet-mcp`, `avocet-hir` | 대형 프로젝트에서 토큰 예산 내 의존성 추출 및 10ms 미만 응답 |
| **Week 34** | MCP 리소스·가드레일 & Streamable HTTP | • `avocet://project/api-index`, `avocet://diagnostics/live` 리소스 구현<br>• 동일 오류 2회 반복 `escalation_recommended: true` 및 계약 약화 금지 `W9001` 구현<br>• 원격 에이전트용 Streamable HTTP 전송 추가 | `avocet-mcp`, `avocet-diag` | 가드레일 시나리오(반복 오류, `requires` 삭제 시도) 100% 차단 검증 |
| **Week 35** | `avocet-lsp` 코어 구현 | • `salsa` 캐시 공유 기반 진단, 호버(타입·계약), 정의 이동, 자동완성 구현<br>• AI-JSON 패치 기반 LSP Code Action(Quick Fix) 및 인라인 `test` CodeLens 연동 | `avocet-lsp`, `avocet-cli` | LSP 프로토콜 통합 테스트 스위트 100% 통과 |
| **Week 36** | VS Code / Cursor IDE 확장 구축 | • `.avo` TextMate 문법 하이라이팅, `avocet lsp`/`avocet mcp` 자동 연결 확장 제작<br>• AI 자가 치유율 벤치마크(30개 코딩 과제) 1차 측정 | `tools/`, `tests/benchmarks` | VS Code·Cursor에서 `.avo` 편집·진단·테스트 실행 정상 동작 |
| **Week 37** | MLIR `linalg` → `affine` → `vector` SIMD | • `std.par` (`map`, `zip_map`, `reduce`) → `avocet.par_map` → `linalg.generic` 하강<br>• One-Shot Bufferization 및 `vector` 다이얼렉트(AVX-512, ARM NEON, RVV) 자동 벡터화 | `avocet-codegen-mlir`, `stdlib` | `scale_add` 등 수치 루프에서 수동 C SIMD 코드와 동등 처리량 달성 |
| **Week 38** | WebAssembly (`wasm32-wasip2`) 백엔드 | • 단일 스레드 비원자적 RC 고정 WASM 하강 경로 구축<br>• `pub struct`/`enum`/`fn` → WASI Component Model **WIT** 자동 생성 | `avocet-codegen-mlir`, `avocet-cli` | Avocet WASM 컴포넌트를 JS(Node) 및 Python(wasmtime) 호스트에서 무래퍼 호출 성공 |
| **Week 39** | ARM64 & RISC-V 크로스 컴파일 | • `--target=aarch64-*`, `--target=riscv64-*` 크로스 컴파일 매트릭스 구성<br>• QEMU/ARM64 러너 기반 CI 테스트 자동화 | `avocet-codegen-mlir`, `runtime/avocet-rt` | x86_64, ARM64, RISC-V, WASM 4개 타깃 교차 테스트 통과 |
| **Week 40** | **`v0.1.0-beta.2` 안정화 및 배포** | • MCP/LSP 지연 시간·메모리 점유율 회귀 점검<br>• `v0.1.0-beta.2` 릴리스 및 VS Code 확장 프리뷰 배포 | 전체 워크스페이스 | MCP <10ms, 4대 타깃 CI 통과, `v0.1.0-beta.2` 배포 완료 |

---

### Release 6: `v0.1.0-beta.3` (Week 41 ~ Week 48 / 8주 · 2개월)

- **목표**: Phase 3 완료 — 제로 코스트 C/Python FFI(Pinning 4대 규칙, Buffer Protocol, DLPack) 및 이기종 GPU 백엔드(CUDA/PTX + SPIR-V) + `avocet-hal` Fat Binary 완성
- **릴리스 게이트**:
  - 별도 래퍼 없이 `sqlite3.h` 및 NumPy/PyTorch 제로 카피 호출 성공
  - 단일 Fat Binary로 CUDA / Metal / Vulkan / CPU SIMD 자동 디스패치 및 OOM 시 무중단 CPU 폴백 검증
  - FFI(`E6010`, `E6022`, `W6030`) 및 GPU 커널(`E5010`) AI-JSON 진단·자동 패치 100% 통과

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 41** | 메모리 Pinning 4대 규칙 & FFI 진단 | • `flags.pinned = 1` 스코프 자동 Pinning, 재진입 콜백 시 강제 CoW, `ffi.PinGuard<T>` 구현<br>• `ffi.View<T>` 탈출 금지(`E6010`), C 포인터 Null 미검증(`E6022`), `defer` 누락(`W6030`) 진단 및 패치 | `avocet-mir`, `avocet-ffi`, `runtime/avocet-rt` | Pinning 4대 규칙 및 `E6010`/`E6022`/`W6030` 스냅샷 테스트 100% 통과 |
| **Week 42** | C FFI (`use c`) 헤더 직접 임포트 | • `libclang` 기반 `.h` 헤더 파서 및 `c_layout` 구조체·함수 시그니처 AST 투영<br>• `ffi { ... }` 블록, 정적/스택 NUL 문자열 최적화, MCP `avocet_query_symbol("c:...")` 연동 | `avocet-ffi`, `avocet-mcp` | `use c "sqlite3.h"` 예제(버전 조회·쿼리 실행) 무래퍼 빌드·실행 통과 |
| **Week 43** | Python FFI (`use py`) & PEP 3118 | • `.pyi` 스텁 파서 및 CPython C-API(`PyObject_Vectorcall`) 프로세스 내 직결<br>• `AvocetPyBuffer` PEP 3118 제로 카피, `PyError` 자동 변환, GIL/Free-Threaded(3.13+) 대응 | `avocet-ffi`, `avocet-mcp`, `runtime/avocet-rt` | `normalize_with_python` NumPy 제로 카피 예제 및 `py:` 심볼 조회 통과 |
| **Week 44** | GPU 커널 아웃라이닝 & 안전 서브셋 | • MLIR `gpu.module` 아웃라이닝 및 커널 내 동적 힙 RC/문자열 금지 정적 검증(`E5010`)<br>• `gpu → nvvm → PTX/CUBIN` 및 `gpu → spirv` (Vulkan/WebGPU/MSL) 이중 코드 생성 | `avocet-codegen-mlir`, `avocet-diag` | `scale_add` 단일 코드에서 PTX·SPIR-V 바이너리 생성 및 `E5010` 스냅샷 통과 |
| **Week 45** | `avocet-hal` Fat Binary & 드라이버 프로빙 | • `.avocet_hal_manifest`, `.avocet_kern_ptx`/`.spv`/`.msl` 섹션 패키징<br>• `dlopen`/`LoadLibrary` 무의존 로딩, `HalBackendVTable` 8개 함수 인터페이스 구현 | `runtime/avocet-hal`, `avocet-codegen-mlir` | GPU 드라이버 미설치 CPU 서버에서 크래시 없이 CPU SIMD로 정상 실행 |
| **Week 46** | `HalBuffer` 상태 머신 & 비용 기반 라우팅 | • `HostOnly`/`DeviceOnly`/`Synced`/`Unified(UMA)` 상태 전이 및 VRAM 슬랩 풀(GPU FBIP) 구현<br>• 임계치(이산 64KB / UMA 16KB) 기반 자동 라우팅, OOM 시 CPU 폴백(`--strict-gpu` 지원) | `runtime/avocet-hal` | CUDA·Vulkan·Metal·CPU 폴백 통합 시나리오 및 GPU FBIP 재사용 검증 |
| **Week 47** | DLPack GPU 텐서 & HAL 관측 가능성 | • `HalBuffer` ↔ PyTorch/JAX `DLManagedTensor` GPU 제로 카피 연동<br>• `AVOCET_HAL_TRACE=1` JSON 트레이스 및 MCP `avocet_profile_hal` 병목 진단 패치 구현 | `avocet-ffi`, `runtime/avocet-hal`, `avocet-mcp` | `run_torch_layer` DLPack 제로 카피 통과, D2H 핑퐁 자동 탐지 패치 확인 |
| **Week 48** | **`v0.1.0-beta.3` 안정화 및 배포** | • Phase 3 전체(AI 툴체인·WASM·FFI·GPU HAL) 통합 회귀 검증<br>• `v0.1.0-beta.3` 릴리스 배포 | 전체 워크스페이스 | C/Python FFI·Fat Binary E2E 통과, `v0.1.0-beta.3` 배포 완료 |

---

### Release 7: `v0.1.0-rc.1` (Week 49 ~ Week 60 / 12주 · 3개월)

- **목표**: Phase 4 전반 — 실전 프로덕션 검증을 위한 Avocet 표준 라이브러리(`stdlib`) 완성, LLM 콜드 스타트 해소용 코드 변환기·합성 데이터셋 구축, 전체 성능·AI 자가 치유 KPI 달성
- **릴리스 게이트**:
  - `stdlib/std/` 핵심 10개 모듈 API 동결 및 인라인 `test`/계약 100% 커버리지
  - AI 코딩 벤치마크(100개 실전 과제) 1~2회 루프 자가 치유 성공률 ≥ 90%
  - 모든 공개 API 변경 동결(Feature Freeze for `v0.1.0`)

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 49** | `std.core`, `std.collections`, `std.arena` | • 기본 컬렉션 메서드(`map`/`filter`/`sort`), 문자열·포매팅 API 완성<br>• 세대 인덱스 아레나 `std.arena.Pool<T>` / `Id<T>` 정식 구현 및 그래프 벤치마크 | `stdlib/std` | 그래프·트리 아레나 테스트 통과 및 캐시 지역성 벤치마크 확보 |
| **Week 50** | `std.fs`, `std.path`, `std.time` | • 파일 시스템 비동기/동기 I/O, 경로 조작, 고해상도 타이머·Duration 구현<br>• 플랫폼별(Linux/macOS/Windows/WASI) 호환성 테스트 | `stdlib/std`, `runtime/avocet-rt` | 4개 OS/WASI 환경 파일·시간 표준 테스트 100% 통과 |
| **Week 51** | `std.json` & 직렬화 트레이트 | • 컴파일 타임 구조체 메타데이터 기반 제로 오버헤드 `std.json.encode`/`decode<T>` 구현<br>• `Serialize`/`Deserialize` 표준 트레이트 정의 | `stdlib/std`, `avocet-hir` | JSON 파싱 처리량 벤치마크 및 계약·에러 테스트 통과 |
| **Week 52** | `std.net` & `std.http` | • 구조적 동시성(`task.scope`) 기반 비동기 TCP/TLS 소켓 및 HTTP/1.1·HTTP/2 클라이언트·서버 구현 | `stdlib/std` | `fetch_dashboard` 실전 비동기 병렬 API 호출 예제 통합 통과 |
| **Week 53** | `std.db` & 리소스 풀링 | • 비동기 커넥션 풀, 트랜잭션(`defer conn.release()`), SQLite/PostgreSQL 드라이버(C FFI 기반) 구현 | `stdlib/std`, `avocet-ffi` | `register_user` 종합 실전 예제 E2E 테스트 통과 |
| **Week 54** | `std.par` & `std.tensor` 완성 | • 다차원 텐서(`std.tensor.Tensor<T>`), 브로드캐스팅, 행렬곱(`matmul`), DLPack·MLIR 퓨전 연동 | `stdlib/std`, `avocet-codegen-mlir`, `runtime/avocet-hal` | CPU SIMD 및 GPU 백엔드 행렬 연산 정확성·성능 벤치마크 통과 |
| **Week 55** | Python / Rust → Avocet 코드 변환기 | • 오픈소스 Python/Rust 코드를 관용적 Avocet(`.avo`) + 계약(`requires`/`ensures`)으로 변환하는 트랜스파일러 구축<br>• MCP 검증 루프 연계 고품질 합성 데이터셋 파이프라인 가동 | `tools/` | 1,000개 이상 검증 통과 `.avo` 합성 샘플 자동 생성 파이프라인 동작 |
| **Week 56** | AI 자가 치유 종합 벤치마크 & 튜닝 | • 100개 실전 과제(CLI, 웹 API, 그래프, FFI, GPU 병렬) 대상 주요 LLM 자가 치유율 측정<br>• 실패 패턴 분석 후 `avocet-spec.md`·AI-JSON 패치 생성기 개선 | `tests/benchmarks`, `avocet-diag`, `docs/spec` | 1~2회 루프 자가 치유 성공률 ≥ 90% 달성 |
| **Week 57** | 패키지 레지스트리 & 문서 생성기(`avocet doc`) | • `avocet pkg publish`/레지스트리 인덱스 프로토콜 구현<br>• 계약·불변식·인라인 예제를 자동 추출하는 `avocet doc` (`llms.txt` 출력 포함) 구현 | `avocet-cli` | 표준 라이브러리 전체 HTML + `llms.txt` 문서 자동 생성 확인 |
| **Week 58** | 보안·메모리·퍼징 종합 감사 | • 컴파일러 프론트엔드/MIR/FFI/HAL 전 계층 퍼징 및 메모리 안전성 감사<br>• 계약 위반·Aliasing·FFI Pinning 경계 취약점 점검 | 전체 워크스페이스, `tests` | Critical/High 버그 0건, ASAN/TSAN 전수 통과 |
| **Week 59** | Feature Freeze & RC 후보 통합 테스트 | • `v0.1.0` 공개 기능 동결(Feature Freeze) 선언<br>• 3개 실전 데모 앱(고속 웹 서버, 데이터/NumPy 파이프라인, GPU 연산 앱) 빌드·검증 | 전체 워크스페이스 | 3개 실전 앱 Debug/Release/WASM 빌드 및 장기 안정성 통과 |
| **Week 60** | **`v0.1.0-rc.1` 릴리스 후보 배포** | • RC 릴리스 노트, 설치 스크립트(Homebrew/Cargo/WinGet), 공식 `avocet-spec.md` v1.0 초안 공개<br>• 외부 얼리어답터 피드백 수집 시작 | 전체 워크스페이스, `docs` | `v0.1.0-rc.1` 태그 발행 및 전 플랫폼 인스톨러 배포 완료 |

---

### Release 8: `v0.1.0` 공식 오픈소스 공개 (Week 61 ~ Week 72 / 12주 · 3개월)

- **목표**: Phase 4 완료 — Avocet으로 작성한 Avocet 컴파일러 **셀프 호스팅(Bootstrap Stage 1 → Stage 2 비트 동일성 검증)** 달성, RC 피드백 반영 및 `v0.1.0` 공식 오픈소스 런칭
- **릴리스 게이트**:
  - 셀프 호스팅 부트스트랩: `Stage 1 (Rust 빌드 avocetc)` → `Stage 2 (Avocet 빌드 avocetc)` → `Stage 3` **Stage 2 == Stage 3 바이너리 결정적 일치**
  - RC 접수 치명·주요 이슈 0건
  - 공식 웹사이트·튜토리얼·`llms.txt`·VS Code/Cursor 확장·오픈소스 라이선스(Apache-2.0 OR MIT) 공개 완료

| 주차 | 핵심 주제 | 주요 구현 과제 | 대상 크레이트/경로 | 주간 완료 기준 (Exit Criteria) |
| :--- | :--- | :--- | :--- | :--- |
| **Week 61** | 셀프 호스팅 부트스트랩 설계 & 진단/렉서 포팅 | • `avocet-diag`, `avocet-lexer`를 Avocet(`.avo`)으로 포팅 및 기존 UI 스냅샷 대조 | `compiler/` (Avocet 셀프 호스팅) | Avocet 작성 렉서·AI-JSON 포매터가 Rust 버전과 출력 100% 일치 |
| **Week 62** | 셀프 호스팅 파서 & AST 포팅 | • 에러 복구 Pratt 파서 및 전체 EBNF AST를 `.avo`로 구현 | `compiler/` | 전체 UI 테스트 파일(250+건) AST 덤프 100% 일치 |
| **Week 63** | 셀프 호스팅 HIR & 타입 체커 포팅 | • 심볼 테이블, 타입 추론, 제네릭, `match` 완전성 검사 `.avo` 포팅 | `compiler/` | 타입 검사 및 `E4xxx` 진단 스냅샷 100% 일치 |
| **Week 64** | 셀프 호스팅 MIR & Perceus 패스 포팅 | • MVS 배타적 접근(`E2041`), 정확 수명 분석, 빌림 추론, FBIP 재사용 분석 `.avo` 포팅 | `compiler/` | MIR 덤프 및 Perceus 재사용 최적화 비율 Rust 버전과 동등 |
| **Week 65** | 셀프 호스팅 코드 생성 & CLI/MCP 연결 | • C FFI를 통한 Cranelift/MLIR/LLVM 바인딩 연결 및 `avocet` CLI·MCP 서버 포팅 | `compiler/`, `avocet-ffi` | Stage 1(Rust 빌드)으로 Stage 2(Avocet 작성) 컴파일러 최초 빌드 성공 |
| **Week 66** | 3단계 부트스트랩 결정성 검증 | • Stage 2로 Stage 3를 컴파일해 바이너리 해시 일치(Reproducible Build) 검증<br>• 셀프 호스팅 컴파일러 빌드 속도·메모리 사용량 튜닝 | `compiler/`, CI | `sha256(Stage2) == sha256(Stage3)` CI 자동 검증 통과 |
| **Week 67** | `v0.1.0-rc.1` 커뮤니티 피드백 & 버그 수정 | • 외부 테스터 리포트 이슈 분류·수정 및 에러 메시지·자동 패치 정밀도 보완 | 전체 워크스페이스 | RC Blocker/Critical 이슈 100% 해결 |
| **Week 68** | 공식 문서·튜토리얼·AI 컨텍스트 확정 | • Avocet 공식 가이드북, 마이그레이션 가이드(Python/Rust/C→Avocet), `avocet-spec.md` v1.0 및 `llms.txt` 최종 확정 | `docs/` | 문서 내 모든 `.avo` 코드 블록 `avocet test` 자동 검증 통과 |
| **Week 69** | 배포 인프라·패키지 채널 리허설 | • GitHub Releases, Homebrew, WinGet, Cargo, Docker 이미지, VS Code/Cursor 마켓플레이스 배포 리허설 | CI / 배포 파이프라인 | 3대 OS(Linux/macOS/Windows) 클린 환경 원커맨드 설치·실행 검증 |
| **Week 70** | 최종 성능·AI 벤치마크 리포트 확정 | • C(`-O3`)/Rust/Python 대비 CPU·WASM·GPU 최종 벤치마크 측정<br>• AI 에이전트 자가 치유율 공식 벤치마크 리포트 공개 준비 | `tests/benchmarks`, `docs/` | 모든 핵심 KPI 목표 달성 확인 및 재현 스크립트 공개 |
| **Week 71** | 최종 릴리스 동결(Hard Freeze) & 보안 서명 | • 코드 동결, 공급망 보안(SBOM, SHA256 체크섬, 바이너리 서명), 라이선스(Apache-2.0 OR MIT) 최종 감사 | 전체 워크스페이스 | 서명된 최종 릴리스 후보 아티팩트 검증 완료 |
| **Week 72** | **`v0.1.0` 공식 오픈소스 런칭** | • `v0.1.0` 태그 발행 및 전 채널 배포<br>• 공식 발표, 합성 데이터셋·벤치마크·로드맵(`v0.2.0` 기획) 공개 | 전체 프로젝트 | **`Avocet v0.1.0` 공식 오픈소스 공개 완료** |

---

## 4. 주간 운영 리듬 및 품질 게이트

1. **매주 금요일 마일스톤 체크포인트**:
   - 해당 주차의 `Exit Criteria` 충족 여부를 `cargo nextest run` + `insta` 스냅샷 + 벤치마크 스크립트로 자동 판정합니다.
   - 미달 시 다음 주 신규 과제 착수 전에 Blocker를 해소하거나 릴리스 묶음 내 잔여 주차에 리밸런싱합니다(단, 릴리스 게이트 기준은 하향하지 않습니다).
2. **Diagnostic-First 원칙 유지**:
   - 모든 새 검사 규칙은 구현 전에 `tests/ui/*.avo`와 기대 AI-JSON 스냅샷을 먼저 커밋합니다.
3. **단일 진실 공급원 동기화**:
   - 문법·표준 라이브러리·진단 코드 변경이 포함된 주간 PR은 반드시 `docs/spec/avocet-spec.md`와 `docs/spec/avocet-spec.ko.md`를 함께 갱신해야 머지됩니다.
