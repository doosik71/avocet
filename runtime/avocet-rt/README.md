# `avocet-rt`

Avocet의 초경량 코어 런타임 크레이트입니다. 64비트 Perceus 객체 헤더 기반 힙 할당기, 지연 해제(Deferred Drop), 스레드 승격 및 FFI Pinning을 제공합니다.

## 주요 역할

- **64비트 객체 헤더 관리**:
  - `0..59` bit: `ref_count` (`0` = 단독 소유)
  - `60..61` bit: `kind` (`00` 스레드 로컬 비원자적, `01` 공유 원자적, `10` 정적 상수)
  - `62..63` bit: `flags` (FFI `pinned`, 디버그 불변식 체크)
- **스레드 경계 자동 승격(Promotion)**: `task.scope` `spawn` 경계를 넘는 객체 트리의 `kind` 비트를 `01`(원자적)로 승격
- **지연 해제 (Deferred Drop)**: 거대한 트리·리스트 해제 시 스택 오버플로와 프레임 드랍을 막기 위한 스레드 로컬 프리리스트 기반 점진 회수
- **FFI Pinning 동기화**: `flags.pinned == 1` 상태에서 재사용(FBIP) 차단 및 강제 CoW, `ffi.PinGuard<T>` 수명 유지

## 관련 문서

- [RFC-0001: MVS + Perceus 메모리 관리 아키텍처](../../docs/rfcs/0001-memory-mvs-perceus.md)
- [RFC-0004: 제로 코스트 FFI 및 Pinning 규칙](../../docs/rfcs/0004-zero-cost-ffi.md)
