# `avocet-mcp`

Avocet 단일 바이너리에 내장되는 **Model Context Protocol (MCP)** 서버 및 메모리 내 가상 버퍼 검증기 크레이트입니다.

## 주요 역할

- **전송 계층**: 로컬 IDE/CLI 에이전트용 `stdio` 및 원격 에이전트용 `Streamable HTTP` 지원
- **증분 캐시 공유**: `salsa` 기반 메모리 내 AST 캐시를 공유해 도구 응답 시간 **10ms 미만** 달성
- **MCP Tools**: `avocet_check`, `avocet_apply_patch`, `avocet_query_symbol`, `avocet_run_tests`, `avocet_slice_context`, `avocet_profile_hal`
- **MCP Resources**:
  - `avocet://spec/compact` (`docs/spec/avocet-spec.md`를 `include_str!`로 컴파일 타임 내장 — 단일 진실 공급원)
  - `avocet://project/api-index`
  - `avocet://diagnostics/live`
- **자가 치유 가드레일**: 동일 오류 2회 반복 시 `escalation_recommended: true` 반환, 계약 삭제/완화 시 `W9001: contract_weakened` 경고

## HAL 프로파일링

`avocet_profile_hal`의 `trace` 인자에 `AVOCET_HAL_TRACE=1`로 수집한 stderr 내용을 전달합니다. 서버는 백엔드별 전송량과 폴백 사유를 집계하고, 같은 프로세스에서 읽어온 리스트가 이후 커널에 재업로드되면 `report.diagnostics`에 `W5011`과 수정 힌트를 반환합니다. 힌트를 반영하기 전에 중간 리스트에 대한 CPU 접근과 다른 사용처를 확인합니다.

## 관련 문서

- [RFC-0002: AI-JSON 에러 포맷 및 내장 MCP 서버 인터페이스](../../docs/rfcs/0002-ai-json-and-mcp.md)
