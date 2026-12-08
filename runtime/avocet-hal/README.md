# `avocet-hal`

Avocet HAL(Hardware Abstraction Layer)은 실행 파일에 내장된 GPU 커널을 **CUDA · Vulkan**(Windows·Linux)과 **Metal**(macOS)에서 실행합니다.

## 빌드와 실행

- `avocet build --fat`은 네이티브 실행 파일에 CPU 코드, 매니페스트, PTX, SPIR-V, 생성 가능한 MSL을 묶습니다. `--emit-obj`를 추가하면 같은 데이터를 포함한 네이티브 오브젝트를 생성합니다.
- `avocet run --fat`은 빌드 후 즉시 실행합니다. 실행 파일은 첫 디스패치에서 시스템 드라이버를 CUDA, Metal, Vulkan 순서로 동적 로딩합니다. `AVOCET_BACKEND=cuda|metal|vulkan`을 지정하면 해당 드라이버를 탐색하며, `AVOCET_BACKEND=cpu`는 탐색을 생략합니다.
- GPU로 하강할 수 있는 `std.par.map`·`zip_map`은 입출력 합계가 이산 GPU에서 64 KiB, 통합 메모리에서 16 KiB 이상이면 GPU를 사용합니다. 입력이 비어 있거나 전송량이 작거나 장치에서 오류가 발생하면 CPU로 실행합니다.
- `avocet build --strict-gpu`와 `avocet run --strict-gpu`는 Fat Binary를 활성화하고 비어 있지 않은 지원 커널을 크기와 관계없이 GPU에서 시도합니다. GPU를 사용할 수 없거나 디스패치가 실패하면 진단을 출력하고 종료 코드 `102`를 반환합니다. 리덕션, 정수 나눗셈·나머지, 32비트 정수 결과 커널은 CPU 경로를 사용합니다.
- `HalBuffer`는 `HostOnly`, `DeviceOnly`, `Synced`, `Unified` 상태를 추적합니다. 크기를 2의 거듭제곱으로 올린 VRAM 할당을 재사용하며, 첫 입력이 Perceus 단독 소유 상태이고 Pinning되지 않았으면 호환되는 출력의 디바이스 저장 공간으로 재사용합니다. 결과는 호출마다 호스트 리스트에 구체화합니다.

## 실행 파일 섹션

| 내용 | ELF | Windows PE/COFF | macOS Mach-O (`__TEXT`) |
| --- | --- | --- | --- |
| JSON 매니페스트 | `.avocet_hal_manifest` | `.avohal` | `__avocet_hal` |
| PTX | `.avocet_kern_ptx` | `.avoptx` | `__avocet_ptx` |
| SPIR-V | `.avocet_kern_spv` | `.avospv` | `__avocet_spv` |
| MSL | `.avocet_kern_msl` | `.avomsl` | `__avocet_msl` |

매니페스트의 모듈 항목은 모듈별 PTX·MSL 범위를 담습니다. 커널 항목은 인자 순서, 블록 크기, 원소당 부동소수점 연산 수와 메모리 바이트 수, SPIR-V 범위를 담습니다. 오프셋은 각 섹션의 시작점을 기준으로 계산합니다. 생성된 코드가 없는 섹션은 생략합니다.

## 관련 문서

- [RFC-0005: Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처](../../docs/rfcs/0005-avocet-hal-runtime.md)
