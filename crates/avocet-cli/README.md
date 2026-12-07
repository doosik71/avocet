# `avocet-cli`

단일 바이너리(`avocet`) 진입점 크레이트입니다.

## 주요 역할

- 통합 CLI 명령어 제공: `avocet build`, `avocet run`, `avocet check`, `avocet test`, `avocet fmt`, `avocet pkg`, `avocet lsp`, `avocet mcp`
- 진단 출력 포맷 전환: 사람용 터미널 출력(`miette`) 및 AI-JSON 출력(`--error-format=ai-json`)
- Debug(Cranelift) 및 Release(MLIR + LLVM/SPIR-V) 파이프라인 디스패치

## 기술 스택 및 마일스톤

- **의존성**: `clap` (derive), `avocet-diag`, `avocet-lexer`, `avocet-parser`, `avocet-hir`, `avocet-mir`, `avocet-codegen-cranelift`, `avocet-mcp`
- **초기 목표 (Week 3)**: `avocet check`, `avocet test` 명령 연결 및 `bank_ok.avo` 네이티브 JIT 실행
