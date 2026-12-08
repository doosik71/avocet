# `avocet-hal`

Avocet HAL(Hardware Abstraction Layer)은 실행 파일에 내장된 GPU 커널을 노출하고 호스트의 **CUDA · Metal · Vulkan** 장치를 탐색하는 런타임입니다.

## Week 45

- `avocet build --fat`은 네이티브 실행 파일에 CPU 코드, 매니페스트, PTX, SPIR-V, 생성 가능한 MSL을 묶습니다. `--emit-obj`를 추가하면 같은 데이터를 포함한 네이티브 오브젝트를 생성합니다.
- 프로세스 시작 시 시스템 드라이버를 동적 로딩합니다. 탐색 순서는 CUDA, Metal, Vulkan이며 가능한 장치가 없으면 CPU를 선택합니다. `AVOCET_BACKEND=cuda|metal|vulkan`은 지정한 드라이버만 탐색하고, `AVOCET_BACKEND=cpu`는 탐색을 생략합니다.
- `HalBackendVTable`은 장치 탐색, 메모리 할당·해제·복사, 모듈 로드, 커널 조회·실행, 스트림 동기화의 C ABI를 정의합니다. CPU 구현이 제공됩니다.
- 빌드한 프로그램은 현재 기존 CPU SIMD 경로로 연산합니다. GPU 실행 연결, `HalBuffer` 상주 상태, 전송 비용에 따른 라우팅은 후속 작업입니다.

| 내용 | ELF | Windows PE/COFF | macOS Mach-O (`__TEXT`) |
| --- | --- | --- | --- |
| JSON 매니페스트 | `.avocet_hal_manifest` | `.avohal` | `__avocet_hal` |
| PTX | `.avocet_kern_ptx` | `.avoptx` | `__avocet_ptx` |
| SPIR-V | `.avocet_kern_spv` | `.avospv` | `__avocet_spv` |
| MSL | `.avocet_kern_msl` | `.avomsl` | `__avocet_msl` |

매니페스트의 모듈 항목은 모듈별 PTX·MSL 범위를 담습니다. 커널 항목은 인자 순서, 블록 크기, 원소당 부동소수점 연산 수와 메모리 바이트 수, SPIR-V 범위를 담습니다. 오프셋은 각 섹션의 시작점을 기준으로 계산합니다. 생성된 코드가 없는 섹션은 생략합니다.

## 관련 문서

- [RFC-0005: Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처](../../docs/rfcs/0005-avocet-hal-runtime.md)
