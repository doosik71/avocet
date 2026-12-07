# `avocet-mir`

중간 표현(MIR) 하강, MVS 배타적 가변 접근 검사, Perceus 참조 카운팅 및 재사용 분석을 담당하는 크레이트입니다.

## 주요 역할

- **MVS 정적 안전성 검사**:
  - 2급 참조 규칙 강제 (구조체 필드 저장·반환 차단)
  - 배타적 가변 접근 위반(`E2041: aliasing_violation`) 및 불변 변수 수정 위반(`E2042: mutability_violation`) 검출
- **Perceus 최적화 패스**:
  - 정확 수명 분석(Exact Liveness) 및 마지막 사용 직후 `drop` 삽입
  - 빌림 매개변수 추론(Borrowing Inference)
  - 재사용 분석(FBIP: `drop_reuse` + `alloc_at`) 및 RC 상쇄(Elision)
  - 탈출 분석(Escape Analysis) 및 스택 승격
- Debug(Cranelift) 및 Release(MLIR) 백엔드의 공통 입력 IR 제공

## 관련 문서

- [RFC-0001: MVS + Perceus 메모리 관리 아키텍처](../../docs/rfcs/0001-memory-mvs-perceus.md)
