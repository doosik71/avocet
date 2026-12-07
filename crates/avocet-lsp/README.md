# `avocet-lsp`

VS Code, Cursor 등 IDE 연동을 위한 Language Server Protocol (LSP) 구현 크레이트입니다.

## 주요 역할

- `avocet-mcp` 및 `avocet check`와 동일한 `salsa` 증분 컴파일 쿼리 엔진을 공유해 실시간 진단·자동완성·정의 이동·호버 타입/계약 표시 제공
- 인라인 `test` 블록 실행 CodeLens 및 AI-JSON 결정적 패치 기반 Quick Fix(Code Action) 연동
- `avocet fmt` 기반 문서 포매팅 지원

## 관련 문서

- [개발 계획서](../../docs/development-plan.md)
- [첫 4주 스프린트 실행 계획](../../docs/sprint-plan-4weeks.md)
