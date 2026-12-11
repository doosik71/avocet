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

## DLPack과 실행 추적

`py.to_dlpack(list)`는 연산 백엔드와 관계없이 독립된 CPU 버퍼를 제공합니다. CUDA 저장은 `Tensor.to_cuda(ordinal)`로 선택합니다. 텐서 내보내기와 `py.from_dlpack`은 원래 장치와 메모리 소유권을 보존합니다. `py.dlpack_to_list`는 지원되는 1차원 텐서의 값을 호스트 리스트로 복사합니다. [텐서 API](../../stdlib/std/tensor.md)

연속 원소별 커널은 직전 출력의 장치 버퍼를 재사용할 수 있습니다. 호스트와 장치 사본을 모두 유지하고, 다음 입력의 원소 타입과 바이트가 모두 일치할 때만 재사용합니다. CUDA의 합계 리덕션은 두 작업 버퍼를 번갈아 쓰며 마지막 스칼라만 읽어옵니다.

`AVOCET_HAL_TRACE=1`은 HAL 디스패치와 DLPack 전송을 stderr에 JSON 줄 단위로 기록합니다. `h2d_bytes`와 `d2h_bytes`는 완료된 디바이스 전송량이며 공유 메모리에 직접 쓰는 경우 0입니다. `elapsed_us`는 HAL 시도에 걸린 시간입니다. 이후 실행되는 CPU 폴백의 시간은 별도로 측정할 수 있습니다. 프로세스 ID와 리스트 ID로 같은 리스트의 GPU 읽기·재업로드를 찾을 수 있습니다.

## 관련 문서

- [RFC-0005: Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처](../../docs/rfcs/0005-avocet-hal-runtime.md)
- [DLPack Python 캡슐과 스트림 명세](https://dmlc.github.io/dlpack/latest/python_spec.html)
