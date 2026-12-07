# `avocet-lexer`

Avocet 소스 코드의 어휘 분석(토크나이징) 및 소스 오프셋 매핑을 담당하는 크레이트입니다.

## 주요 역할

- 키워드(`pub`, `async`, `fn`, `let`, `mut`, `const`, `struct`, `enum`, `trait`, `impl`, `use`, `return`, `if`, `else`, `match`, `for`, `while`, `defer`, `requires`, `ensures`, `invariant`, `old`, `test`, `assert`, `and`, `or`, `not`, `true`, `false`, `none`, `ffi`, `await`) 및 리터럴/연산자 토큰화
- 세미콜론(`;`), `::`, `&&`, `||`, `!` 등 금지 패턴 감지 시 친절한 `E1xxx` AI-JSON 진단 생성
- 정확한 행·열·바이트 오프셋(`Span`) 매핑 제공

## 관련 문서

- [Avocet 핵심 문법 명세서 (EBNF)](../../docs/spec/grammar-ebnf.md)
