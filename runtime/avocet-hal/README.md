# `avocet-hal`

단일 Fat Binary 내부에 내장되어 실행 환경에 따라 **CUDA · Metal · Vulkan(SPIR-V) · CPU SIMD** 백엔드를 자동 선택하고 이기종 메모리를 관리하는 **Avocet HAL(Hardware Abstraction Layer)** 런타임입니다.

> **주의**: Phase 3+ 대상이며 초기 개발(Week 1~4)에서는 루트 워크스페이스 `exclude`로 분리합니다.

## 주요 역할

- **무의존 동적 로딩**: `dlopen` / `LoadLibrary`를 사용해 GPU 드라이버가 없는 환경에서도 크래시 없이 CPU SIMD로 폴백
- **비용 기반 자동 라우팅**: `AVOCET_BACKEND` 환경 변수 우선 적용, 미지정 시 `CUDA → Metal → Vulkan → CPU SIMD` 탐색 후 버퍼 크기(이산 GPU 64KB / UMA 16KB 임계치)와 상주 위치에 따라 동적 분기
- **이중 상태 머신 (`HalBuffer`)**: `HostOnly`, `DeviceOnly`, `Synced`, `Unified(UMA)` 상태 추적 및 GPU FBIP용 VRAM 슬랩 풀(Sub-Allocator) 관리
- **백엔드 추상화 (`HalBackendVTable`)**: 8개 C ABI 함수 기반 드라이버 플러그인 구조
- **관측 가능성**: `AVOCET_HAL_TRACE=1` JSON 트레이스 출력 및 MCP `avocet_profile_hal` 연동

## 관련 문서

- [RFC-0005: Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처](../../docs/rfcs/0005-avocet-hal-runtime.md)
