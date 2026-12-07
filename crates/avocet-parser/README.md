# `avocet-parser`

오류 복구(Error Recovery)를 지원하는 수기 재귀 하강 / Pratt 파서 및 AST 정의 크레이트입니다.

## 주요 역할

- EBNF 문법 기반 최상위 선언(`use`, `const`, `fn`, `struct`, `enum`, `trait`, `impl`, `test`), 구문, 표현식 파싱
- 구문 오류가 발생해도 패닉 없이 복구하여 다수의 `E1xxx` 진단을 한 번에 보고
- `requires` / `ensures` / `invariant` 계약 절 및 `old(...)` 표현식 원문 텍스트와 AST 노드 보존
- `salsa` 증분 쿼리 엔진과 연동 가능한 불변 AST 구조 설계

## 관련 문서

- [Avocet 핵심 문법 명세서 (EBNF)](../../docs/spec/grammar-ebnf.md)
- [첫 4주 스프린트 실행 계획](../../docs/sprint-plan-4weeks.md)
