# `avocet-diag`

소스 위치(`Span`), 진단 코드 체계, AI-JSON 직렬화 및 결정적 AST 패치 생성을 담당하는 크레이트입니다.

## 주요 역할

- `Span`(파일·행·열·바이트 오프셋) 및 `primary` / `conflict` 다중 스팬 모델링
- AI-JSON v1.0 스키마(`--error-format=ai-json`) 직렬화 (`serde`, `serde_json`)
- 에러 코드 체계 관리:
  - `E1xxx`: 문법 오류
  - `E2xxx`: 메모리/Aliasing(`E2041`) 및 불변성(`E2042`) 위반
  - `E3xxx`: 계약 사전 조건(`E3012`) / 사후 조건(`E3013`) / 단언(`E3099`) 위반
  - `E4xxx`: 타입 불일치
  - `E5xxx`: GPU/병렬 커널 안전 규칙 위반 (`E5010`)
  - `E6xxx` / `W6xxx`: FFI 안전 규칙 위반 (`E6010`, `E6022`, `W6030`)
  - `W9xxx`: MCP 가드레일 경고 (`W9001: contract_weakened`)
- 기계 적용 가능 패치(`patches[].edits`, `confidence`, `safe_auto_apply`) 생성

## 관련 문서

- [RFC-0002: AI-JSON 에러 포맷 및 내장 MCP 서버](../../docs/rfcs/0002-ai-json-and-mcp.md)
