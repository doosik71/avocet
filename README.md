# Avocet (`.avo`) — 차세대 AI-Native 범용 컴파일 언어

Avocet은 **C의 실행 속도**, **Python의 간결한 문법**, **Rust의 메모리 안전성**을 결합하고, **바이브 코딩(Vibe Coding)** 환경에서 AI 에이전트가 최소한의 오류로 코드를 생성·검증할 수 있도록 설계된 차세대 이기종(CPU·WASM·GPU) 범용 컴파일 언어입니다.

- **공식 언어명 / CLI**: `Avocet` / `avocet`
- **소스 파일 확장자**: `.avo`

> 본 저장소의 설계 문서는 초기 기획안([`docs/차세대 AI 프로그래밍 언어 Aura 개발 계획서.pdf`](docs/차세대%20AI%20프로그래밍%20언어%20Aura%20개발%20계획서.pdf))을 기반으로 체계화되었으며, 최종 언어명 **Avocet** 및 확장자 **`.avo`** 기준으로 업데이트되었습니다.

## 핵심 특징

- **명시적 라이프타임(`'a`)·GC 없는 메모리 안전성**: 가변 값 의미론(Mutable Value Semantics, MVS)과 Perceus 정밀 참조 카운팅·제자리 재사용(FBIP)을 결합해 순환 참조와 데이터 레이스를 컴파일 타임에 차단하고 C급 속도를 달성합니다.
- **단일 코드베이스 이기종 컴파일**: CPU·WebAssembly·GPU를 공통 프런트엔드로 다룹니다. 아래 현재 지원 범위와 마일스톤에서 타깃별 진척을 확인할 수 있습니다.
- **AI-Native 자가 치유 아키텍처**: 단일 정규 문법, 내장 계약, 인라인 `test` 블록, 기계 적용 가능 패치가 포함된 AI-JSON 진단과 내장 MCP 서버를 제공합니다.
- **제로 코스트 C / Python FFI**: 별도 래퍼 없이 C 헤더(`use c`)와 Python 모듈(`use py`)을 직접 호출하며, 64비트 객체 헤더의 `pinned` 비트와 PEP 3118 Buffer Protocol·DLPack으로 메모리 안전성과 제로 카피를 양립합니다.

## 현재 지원 범위

- Debug는 Cranelift AOT를 사용합니다. Release는 지원되는 호스트 프로그램의 LLVM IR을 `clang -O3` 또는 `llc -O3`로 컴파일하고 런타임과 링크합니다. LLVM 도구가 없거나 프로그램이 지원 범위를 벗어나면 경고와 함께 Cranelift를 사용합니다. `--emit-llvm-ir`로 IR을 저장할 수 있습니다.
- `avocet build --target=wasm32-wasip2`는 코어 `.wasm`, WASI Preview 2 `.component.wasm`, `.wit`를 생성합니다. 컴포넌트에서 스칼라·문자열·리스트·레코드·열거형을 WIT로 교환할 수 있고, `print`, `std.fs`·`std.path`·`std.time`을 사용할 수 있습니다. 파일 접근은 호스트가 열어 준 디렉터리로 제한됩니다. [WASM 백엔드](crates/avocet-codegen-mlir/README.md#webassembly와-wasi) · [마일스톤](docs/milestone.md)
- `v0.1.0-beta.4`부터 일반 코드 경로의 Perceus 메모리 회수, `task.scope` 구조적 동시성, 맵과 클로저 값이 네이티브 코드에서 실행됩니다. 아직 실행되지 않는 네이티브 구문은 `check`가 `E4017`로 보고합니다. [현재 명세](docs/spec/avocet-spec.ko.md) · [beta.4 릴리스 검증 보고서](docs/reports/phase4a-v0.1.0-beta.4.md#5-known-limitations) · [보완 항목 일정](docs/milestone.md#보완-항목-배치표)

## 시작하기

`avocet pkg init`으로 첫 패키지를 만들고 `avocet test`로 인라인 테스트를 실행할 수 있습니다. `avocet spec`으로 내장 명세를 오프라인에서 읽을 수 있습니다. [설치 후 첫 테스트와 MCP 연결](docs/tutorials/10-diagnostics-and-builds.md)

## 프로젝트 디렉터리 구조

```text
avocet/
├── README.md                              # 프로젝트 개요 및 문서 인덱스
├── docs/
│   ├── development-plan.md                # 개발 계획서 (비전, 전략, 18개월 로드맵, 팀, 리스크)
│   ├── milestone.md                       # 주간 개발 마일스톤 및 버전 배포 계획
│   ├── sprint-plan-4weeks.md              # 모노레포·기술 스택(Cargo.toml) 및 첫 4주 스프린트 실행 계획
│   ├── naming-review.md                   # 언어 네이밍 최종 결정(Avocet / .avo) 및 후보 검토 기록
│   ├── spec/
│   │   ├── avocet-spec.md                 # 공식 영문 압축 명세 (MCP avocet://spec/compact)
│   │   ├── avocet-spec.ko.md              # 영문 압축 명세의 한국어 동기화본
│   │   └── grammar-ebnf.md                # 핵심 문법 명세서(EBNF), 코드 예시, let vs const
│   ├── reports/                           # 릴리스 성능 벤치마크 및 메모리 감사 리포트
│   └── rfcs/
│       ├── README.md                      # RFC 인덱스 및 작성 규칙
│       ├── 0001-memory-mvs-perceus.md     # MVS + Perceus 메모리 관리 아키텍처
│       ├── 0002-ai-json-and-mcp.md        # AI-JSON 에러 포맷 및 내장 MCP 서버 인터페이스
│       ├── 0003-backend-mlir-llvm.md      # 듀얼 백엔드(Cranelift / MLIR+LLVM) 아키텍처
│       ├── 0004-zero-cost-ffi.md          # 제로 코스트 C/Python FFI 및 Pinning 규칙
│       └── 0005-avocet-hal-runtime.md     # Avocet HAL 이기종 런타임 및 Fat Binary
├── crates/
│   ├── avocet-cli/                        # 단일 바이너리 CLI (build, run, check, test, spec, fmt, pkg, mcp, lsp)
│   ├── avocet-diag/                       # Span, AI-JSON 직렬화, 결정적 AST 패치 생성기
│   ├── avocet-lexer/                      # 토크나이저 및 소스 오프셋 매핑
│   ├── avocet-parser/                     # 오류 복구 지원 Pratt 파서 및 AST
│   ├── avocet-hir/                        # 이름 해석, 정적 타입 추론, 트레잇/계약 정규화
│   ├── avocet-mir/                        # MVS 배타적 접근(E2041) 검사, Perceus RC/재사용 분석
│   ├── avocet-codegen-cranelift/          # Phase 1~2 초고속 디버그 백엔드 (CPU/WASM)
│   ├── avocet-codegen-mlir/               # Phase 3+ MLIR(avocet dialect) + LLVM/SPIR-V/NVPTX
│   ├── avocet-ffi/                        # C 헤더(libclang) 및 Python C-API/Buffer/DLPack 바인더
│   ├── avocet-mcp/                        # 내장 MCP 서버(stdio/HTTP) 및 가상 버퍼 검증기
│   └── avocet-lsp/                        # IDE 연동용 Language Server (salsa 쿼리 공유)
├── runtime/
│   ├── avocet-rt/                         # 64비트 Perceus 힙 할당기, Deferred Drop, Pinning
│   └── avocet-hal/                        # dlopen 기반 CUDA/Metal/Vulkan/CPU SIMD 디스패처
├── stdlib/                                # Avocet 표준 라이브러리 (std.fs, std.par, std.arena 등)
├── tests/
│   ├── ui/                                # 컴파일 성공 및 AI-JSON 에러 스냅샷 테스트
│   └── benchmarks/                        # 성능 KPI 및 AI 자가 치유율 벤치마크
└── tools/
    ├── transpile/                         # Python/Rust → Avocet 변환 및 MCP 검증 데이터셋 생성
    └── proto-py/                          # Phase 0 검증용 Python 프로토타입(avocet_proto.py)
```

## 문서 인덱스

- [Avocet 설치 가이드](docs/installation-guide.md) — 소스 빌드, Windows 시스템 설치, PATH 설정과 설치 확인
- [Avocet 튜토리얼](docs/tutorials/README.md) — 첫 프로그램, 인라인 테스트, 값 의미론, 패키지까지 단계별 실습
- [Python / Rust → Avocet 변환기](tools/transpile/README.md) — 스칼라 함수 변환과 MCP 검증 합성 데이터셋
- [Avocet 예제 모음](docs/examples/README.md) — 튜토리얼 소스, 기능별 실습, 패키지 및 진단 예제

### 1. 기획 및 실행 계획

- [개발 계획서](docs/development-plan.md) — 목표, 언어 비교, 핵심 설계 전략, 18개월 로드맵, 팀 구성, 리스크 대응
- [주간 개발 마일스톤 및 버전 배포 계획](docs/milestone.md) — 주간 완료 기준과 SemVer 릴리스 일정
- [첫 4주 스프린트 실행 계획 및 워크스페이스 설정](docs/sprint-plan-4weeks.md) — 기술 스택, 루트 `Cargo.toml` 설정, Week 1~4 수직 슬라이스 계획
- [언어 네이밍 검토 및 최종 결정](docs/naming-review.md) — **Avocet (`.avo`)** 최종 확정 배경 및 대안 후보 비교 기록

### 2. 언어 명세서 (Specification) 및 벤치마크 리포트

- [Avocet Language Compact Specification (EN, v0.4.13)](docs/spec/avocet-spec.md) — MCP 리소스 `avocet://spec/compact` 단일 진실 공급원
- [Avocet 언어 압축 명세서 (KR, v0.4.13)](docs/spec/avocet-spec.ko.md) — 한국어 압축 명세서
- [Avocet 핵심 문법 명세서 (EBNF) 및 상세 예시](docs/spec/grammar-ebnf.md) — EBNF 문법, 기능별 코드 예시, `let` vs `const` 비교
- [Phase 2 종료 QA 및 벤치마크 리포트 (`v0.1.0-beta.1`)](docs/reports/phase2-v0.1.0-beta.1.md) — Debug/Release 빌드, 1만 줄 증분 빌드, Perceus FBIP, CPU 벤치마크 및 동시성 QA 종합 리포트
- [Phase 3B 릴리스 검증 (`v0.1.0-beta.3`)](docs/reports/phase3b-v0.1.0-beta.3.md) — C/Python FFI, GPU 디스패치, DLPack 및 배포 아카이브 검증
- [Phase 4A 전반 릴리스 검증 (`v0.1.0-beta.4`)](docs/reports/phase4a-v0.1.0-beta.4.md) — 메모리 회수·MVS·구조적 동시성·LLVM Release·맵과 클로저 값 통합 회귀
- [Perceus 성능 프로파일링 및 메모리 감사 리포트 (`v0.1.0-alpha.3`)](docs/reports/perceus-v0.1.0-alpha.3.md) — 64비트 헤더, FBIP, 지연 해제(Deferred Drop) 감사 기록
- [`std.arena` 캐시 지역성 벤치마크 (Week 49)](tests/benchmarks/arena_locality_report.md) — `Pool<T>`/`Id<T>` 순회와 힙 포인터 추적 비교, 격자 그래프 BFS

### 3. 아키텍처 RFC

- [RFC 인덱스](docs/rfcs/README.md)
- [RFC-0001: MVS + Perceus 메모리 관리 아키텍처](docs/rfcs/0001-memory-mvs-perceus.md)
- [RFC-0002: AI-JSON 에러 포맷 및 내장 MCP 서버 인터페이스](docs/rfcs/0002-ai-json-and-mcp.md)
- [RFC-0003: MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처](docs/rfcs/0003-backend-mlir-llvm.md)
- [RFC-0004: 제로 코스트 C/Python FFI 및 메모리 Pinning 규칙](docs/rfcs/0004-zero-cost-ffi.md)
- [RFC-0005: Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처](docs/rfcs/0005-avocet-hal-runtime.md)
