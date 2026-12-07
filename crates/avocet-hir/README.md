# `avocet-hir`

고수준 중간 표현(HIR) 생성, 이름 해석, 정적 타입 추론 및 트레잇·계약 정규화를 담당하는 크레이트입니다.

## 주요 역할

- 모듈 경로(`.`) 기반 심볼 테이블 구축 및 이름 해석
- 함수 경계(매개변수·반환 타입) 명시 타입 검사 및 지역 `let` 바인딩 타입 추론
- 암묵적 숫자 형변환 금지 검사 및 `match` 완전성 검사(Exhaustive Check)
- `struct` 불변식(`invariant`) 및 `fn` 계약(`requires`/`ensures`) 정규화
- `avocet_query_symbol` 및 `avocet://project/api-index`를 위한 심볼 메타데이터 제공

## 초기 목표 (Week 2)

- 심볼 테이블, 함수 경계 타입 검사, 지역 변수 타입 추론 구현
