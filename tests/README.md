# Avocet 테스트 스위트 (`tests`)

Avocet은 **AI-JSON 우선 개발(Diagnostic-First)** 원칙에 따라 컴파일러 기능보다 스냅샷 테스트와 검증 지표를 먼저 고정합니다.

## 하위 디렉터리

- [`tests/ui/`](ui/README.md): 컴파일 성공 및 AI-JSON 에러(`--error-format=ai-json`) 스냅샷 회귀 테스트 (`insta` / `trybuild` 스타일)
- `tests/workspaces/`: 여러 패키지로 된 작업 공간 픽스처 (예: 모듈 간 호출의 메모리 회수 탐침)
- [`tests/benchmarks/`](benchmarks/README.md): C(`-O3`)/Rust 대비 실행 속도 벤치마크 및 AI 에이전트 1~2회 자가 치유율 평가 스위트

## CI 검증 도구

- `cargo-nextest` + `insta` + `proptest` (계약 퍼징 테스트)
