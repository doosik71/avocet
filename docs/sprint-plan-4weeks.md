# Avocet 모노레포 구성, 초기 기술 스택 및 첫 4주 스프린트 실행 계획

Avocet 컴파일러·런타임·AI 툴체인을 단일 바이너리(`avocet`, 소스 확장자 `.avo`)로 통합 개발하기 위해 **Rust Cargo Workspace 기반 모노레포**를 구성합니다. 증분 컴파일 캐시(`salsa`), 빠른 디버그 백엔드(`cranelift`), AI-JSON/MCP 서버를 초기부터 한 저장소에서 긴밀하게 결합하는 구조입니다.

> 본 문서의 Week 1~4 스프린트는 전체 84주 로드맵 중 첫 번째 릴리스 묶음인 **`v0.1.0-alpha.1` (Week 1~6)**의 핵심 수직 슬라이스에 해당합니다. 전체 주간 일정 및 버전 배포 계획은 [`docs/milestone.md`](milestone.md)를 참고하세요.

---

## 1. 모노레포 디렉터리 구조 (`avocet-lang/`)

```text
avocet-lang/
├── Cargo.toml                        # Workspace 루트 (공통 의존성 및 프로필 관리)
├── docs/
│   ├── milestone.md                  # 1주 단위 전체 개발 계획(W1~W72) 및 버전 배포 계획
│   ├── rfcs/                         # 언어 설계 RFC 문서
│   └── spec/
│       └── avocet-spec.md            # MCP(avocet://spec/compact)로 배포되는 공식 압축 명세
├── crates/
│   ├── avocet-cli/                     # 단일 바이너리 진입점 (build, run, check, test, mcp, lsp)
│   ├── avocet-diag/                    # Span, AI-JSON 직렬화, 결정적 AST 패치 생성기
│   ├── avocet-lexer/                   # 토크나이저 및 소스 오프셋 매핑
│   ├── avocet-parser/                  # 오류 복구(Error Recovery) 지원 Pratt 파서 및 AST
│   ├── avocet-hir/                     # 이름 해석, 정적 타입 추론, 트레잇/계약(Contract) 정규화
│   ├── avocet-mir/                     # MVS 배타적 접근(E2041) 검사, Perceus RC/재사용 분석
│   ├── avocet-codegen-cranelift/       # Phase 1~2용 초고속 디버그 백엔드 (CPU/WASM)
│   ├── avocet-codegen-mlir/            # Phase 3+용 MLIR(avocet dialect) + LLVM/SPIR-V/NVPTX 백엔드
│   ├── avocet-ffi/                     # C 헤더(libclang) 및 Python C-API/Buffer/DLPack 바인더
│   ├── avocet-mcp/                     # 내장 MCP 서버(stdio/HTTP) 및 가상 버퍼 검증기
│   └── avocet-lsp/                     # IDE 연동용 Language Server (salsa 쿼리 공유)
├── runtime/
│   ├── avocet-rt/                      # 64비트 Perceus 힙 할당기, 지연 해제(Deferred Drop), Pinning
│   └── avocet-hal/                     # 동적 로딩(dlopen) 기반 CUDA/Metal/Vulkan/CPU SIMD 디스패처
├── stdlib/                           # Avocet으로 작성되는 표준 라이브러리 (std.fs, std.par, std.arena 등)
├── tests/
│   ├── ui/                           # 컴파일 성공/AI-JSON 에러 스냅샷 테스트 (insta/trybuild 스타일)
│   └── benchmarks/                   # C/Rust 대비 실행 속도 및 AI 에이전트 1~2회 치유율 벤치마크
└── tools/
    └── proto-py/                     # Phase 0 검증용 Python 프로토타입(avocet_proto.py) 및 회귀 비교 스크립트
```

---

## 2. 초기 기술 스택 및 워크스페이스 설정

초기 4주~6개월은 MLIR/LLVM 빌드 병목을 피하고 **프론트엔드·Perceus·MCP 루프**를 빠르게 완성하는 데 집중합니다.

| 계층                 | 선정 기술 / 크레이트                                      | 선정 이유                                                                               |
| :------------------- | :-------------------------------------------------------- | :-------------------------------------------------------------------------------------- |
| **부트스트랩 언어**  | Rust (Edition 2024, MSRV 1.85+)                           | 컴파일러 AST/IR 안전성, Cranelift·Salsa 생태계 직결                                     |
| **증분 컴파일 엔진** | `salsa`                                                   | `avocet check`, `avocet mcp`, `avocet lsp`가 메모리 내 AST 캐시를 공유 (10ms 미만 응답) |
| **Debug 코드 생성**  | `cranelift-codegen`, `cranelift-jit`                      | LLVM 대비 빌드 속도 10배 이상 빠름, 순수 Rust 의존성                                    |
| **Release / 이기종** | Rust MLIR 표현과 텍스트 방출, 외부 `mlir-opt`와 LLVM 도구 | CLI의 `mlir` 기능으로 제공하며 Week 57에서 구현 방식을 확정                             |
| **CLI 및 직렬화**    | `clap`, `serde`, `serde_json`, `miette`                   | AI-JSON(`--error-format=ai-json`)과 사람용 터미널 출력 동시 지원                        |
| **스냅샷 테스트**    | `insta`, `proptest`                                       | 파서 에러 복구·AI-JSON 출력 회귀 검증 및 계약 퍼징 테스트                               |
| **CI / 빌드 가속**   | GitHub Actions + `cargo-nextest` + `sccache`              | PR마다 UI 스냅샷 테스트와 AI-JSON 스키마 유효성 자동 검증                               |

### 루트 `Cargo.toml` 초기 설정 예시

```toml
[workspace]
resolver = "2"
members = [
    "crates/avocet-cli",
    "crates/avocet-diag",
    "crates/avocet-lexer",
    "crates/avocet-parser",
    "crates/avocet-hir",
    "crates/avocet-mir",
    "crates/avocet-codegen-cranelift",
    "crates/avocet-mcp",
    "runtime/avocet-rt",
]
# Phase 3 전까지 무거운 MLIR/FFI 크레이트는 기본 빌드에서 제외
exclude = ["crates/avocet-codegen-mlir", "crates/avocet-ffi", "runtime/avocet-hal"]

[workspace.package]
version = "0.1.0-alpha.1"
edition = "2024"
license = "Apache-2.0 OR MIT"

[workspace.dependencies]
clap = { version = "4.5", features = ["derive"] }
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
salsa = "0.18"
cranelift-codegen = "0.116"
cranelift-jit = "0.116"
insta = { version = "1.42", features = ["json"] }
```

---

## 3. 첫 4주 스프린트 실행 계획 (End-to-End 수직 슬라이스)

첫 4주의 목표는 거대한 명세를 한 번에 구현하는 것이 아니라, `avocet test`와 `avocet mcp`가 실제 네이티브 기계어(Cranelift JIT)로 동작하는 **최소 수직 슬라이스(Vertical Slice)**를 완성하는 것입니다.

| 주차       | 핵심 목표                        | 주요 구현 과제                                                                                                                                                                                                                              | 완료 기준 (Exit Criteria)                                                                                                                                 |
| :--------- | :------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :-------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Week 1** | **기반 구축 & 프론트엔드**       | • Cargo Workspace·CI(`nextest`, `insta`) 셋업<br>• `avocet-diag` AI-JSON v1.0 스키마 및 `Span` 정의<br>• `avocet-lexer`, `avocet-parser` 핵심 문법(`fn`, `let`/`mut`, `if`, `return`, `requires`/`ensures`, `test`, `assert`) 구현          | • `bank_ok.avo` 등 20개 UI 테스트 파일 파싱 통과<br>• 문법 오류 시 패닉 없이 `E1xxx` AI-JSON 출력                                                         |
| **Week 2** | **정적 분석 & MVS 안전성**       | • `avocet-hir`: 심볼 테이블, 함수 경계 타입 검사, 지역 변수 타입 추론<br>• `avocet-mir`: 배타적 가변 접근(`E2041`) 및 불변 변수 수정(`E2042`) 정적 검사기<br>• `avocet-diag`: `E2041`/`E2042` 자동 수정 패치(`edits`) 생성                  | • `transfer(acc, acc, 300)`에서 `primary`+`conflict` 스팬 및 `.clone()` 패치 정확 출력<br>• 스냅샷 테스트 100% 통과                                       |
| **Week 3** | **Cranelift 실행 & 계약 검증**   | • `avocet-codegen-cranelift`: 정수·불리언·조건문·함수 호출·`mut` 포인터 전달 JIT 컴파일<br>• `requires` / `old(...)` / `ensures` 런타임 단언 코드 생성<br>• `avocet-cli`: `avocet check`, `avocet test` 명령 연결                           | • `avocet test bank_ok.avo`가 네이티브 JIT로 50ms 이내 실행·통과<br>• 계약 위반 시 `E3012`/`E3013` AI-JSON 출력                                           |
| **Week 4** | **내장 MCP 서버 & AI 루프 실증** | • `salsa` 기반 메모리 내 가상 버퍼 검증 파이프라인 연결<br>• `avocet-mcp`: stdio 전송, `avocet_check`, `avocet_apply_patch`, `avocet_run_tests`, `avocet://spec/compact` 리소스 구현<br>• Cursor / Claude Code 연동 실전 바이브 코딩 테스트 | • 외부 AI 에이전트가 MCP로 `avocet_check` → `avocet_apply_patch` → `avocet_run_tests` 루프를 2회 이내로 완주<br>• 가상 버퍼 검사 응답 시간 10ms 미만 달성 |

---

## 4. 첫 4주 운영 시 핵심 리스크 통제 규칙

1. **MLIR·GPU 조기 도입 금지**: Week 4까지는 `avocet-codegen-mlir`와 `avocet-hal`에 손을 대지 않습니다. 프론트엔드 AST와 MIR 구조가 안정화되기 전에 MLIR 바인딩을 붙이면 빌드 시간과 유지보수 비용이 급증합니다.
2. **AI-JSON 우선 개발 (Diagnostic-First)**: 새로운 검사 규칙을 추가할 때마다 기능 코드보다 먼저 `tests/ui/`에 기대되는 AI-JSON 스냅샷 테스트를 작성해, 에러 품질과 패치 정확도가 퇴보하지 않도록 고정합니다.
3. **단일 진실 공급원 (Single Source of Truth)**: `docs/spec/avocet-spec.md`는 `include_str!` 매크로로 `avocet-mcp` 바이너리에 컴파일 타임 내장하여, 컴파일러 버전과 AI 에이전트가 읽는 문법 명세가 어긋나는 현상을 원천 차단합니다.
