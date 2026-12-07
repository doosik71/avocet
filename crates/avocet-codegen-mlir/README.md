# `avocet-codegen-mlir`

Phase 3+용 Release 및 이기종(CPU SIMD, WASM/WASI 0.2, CUDA/PTX, SPIR-V) 최적화 백엔드 크레이트입니다.

> **주의**: 초기 빌드 시간 보호를 위해 Phase 3 전까지 루트 `Cargo.toml`의 기본 `members`에서 제외(`exclude`)되며 `--features mlir` 플래그로 분리 활성화합니다.

## 주요 역할

- 전용 `avocet` MLIR 다이얼렉트(`avocet.dup`, `avocet.drop_reuse`, `avocet.alloc_at`, `avocet.assume`, `avocet.assert`, `avocet.par_map`, `avocet.par_reduce`, `avocet.task.scope`, `avocet.task.spawn`) 정의 및 `melior` / `llvm-sys` 연동
- 5단계 점진적 하강 파이프라인(MIR → `avocet` MLIR → Bufferization → Kernel Outlining → Target Lowering → Fat Binary)
- GPU 커널 내 동적 RC 금지 정적 검증(`E5010: dynamic_rc_in_kernel`)
- WASI 0.2 Component Model용 WIT 명세 자동 생성

## 관련 문서

- [RFC-0003: MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처](../../docs/rfcs/0003-backend-mlir-llvm.md)
- [RFC-0005: Avocet HAL 이기종 런타임](../../docs/rfcs/0005-avocet-hal-runtime.md)
