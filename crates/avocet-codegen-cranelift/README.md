# `avocet-codegen-cranelift`

Phase 1~2용 초고속 디버그 및 JIT 코드 생성 백엔드 크레이트입니다.

## 주요 역할

- `cranelift-codegen` / `cranelift-jit`을 활용한 밀리초 단위 증분 컴파일 (1만 줄 기준 100ms 미만 목표)
- 호스트 CPU(x86_64, ARM64) 및 WASM 타깃 디버그 빌드 지원
- `requires` / `old(...)` / `ensures` 런타임 단언 코드 및 인라인 `test` 블록 JIT 실행 코드 생성
- `mut` 매개변수 포인터 전달 및 Perceus RC 런타임(`avocet-rt`) 호출 하강

## 관련 문서

- [RFC-0003: MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처](../../docs/rfcs/0003-backend-mlir-llvm.md)
- [첫 4주 스프린트 실행 계획](../../docs/sprint-plan-4weeks.md)
