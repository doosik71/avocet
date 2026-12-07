# RFC-0005: Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처

- **상태**: Frozen (Phase 1 — `v0.1.0-alpha.2`)
- **관련 크레이트**: `runtime/avocet-hal`, `runtime/avocet-rt`, `avocet-codegen-mlir`, `avocet-mcp`

## 개요

**Avocet HAL(Hardware Abstraction Layer)**은 컴파일된 단일 바이너리(Fat Binary) 내부에 내장된 초경량 런타임 계층입니다. 드라이버 정적 링크 없이 실행 시점에 호스트 하드웨어를 탐지하고, 작업 크기와 메모리 위치에 따라 **CUDA · Metal · Vulkan(SPIR-V) · CPU SIMD** 중 가장 빠른 경로로 연산을 자동 라우팅합니다.

---

## 1. 단일 팻 바이너리(Fat Binary) 구조 및 무의존 로딩

GPU 드라이버가 없는 CPU 전용 서버에서도 Avocet 바이너리가 `libcuda.so not found` 오류로 죽지 않도록, 모든 GPU API는 **동적 지연 로딩(`dlopen` / `LoadLibrary`)**으로 연결합니다.

| 바이너리 섹션 | 포함 내용 | 로딩 시점 |
| :--- | :--- | :--- |
| `.text` | 호스트 CPU 코드 + CPU SIMD 폴백 커널 (항상 포함) | 프로세스 시작 시 |
| `.avocet_hal_manifest` | 커널 ID, 파라미터 레이아웃, 예상 연산량(FLOPs/Byte) 메타데이터 | HAL 초기화 시 |
| `.avocet_kern_ptx` | NVIDIA용 PTX (필요 시 CUBIN 포함) | CUDA 백엔드 선택 시 |
| `.avocet_kern_spv` | 크로스벤더 SPIR-V 바이너리 (Vulkan / WebGPU) | Vulkan 백엔드 선택 시 |
| `.avocet_kern_msl` | Apple Silicon용 컴파일된 Metal Air / MSL | macOS/iOS Metal 선택 시 |

- **하드웨어별 드라이버 탐지 방식**: 런타임 초기화 시 OS별 동적 라이브러리(`libcuda.so.1` / `nvcuda.dll`, `Metal.framework`, `libvulkan.so.1` / `vulkan-1.dll`)만 순차적으로 `dlopen`하여 존재 여부와 Compute Capability를 확인합니다. 라이브러리가 없으면 즉시 다음 우선순위 백엔드로 넘어갑니다.

---

## 2. 런타임 자동 선택 및 비용 기반 디스패치 흐름

GPU가 장착된 환경이라도 소규모 배열에 `std.par.map`을 GPU로 보내면 PCIe 전송과 커널 런치 지연 때문에 CPU보다 느립니다. Avocet HAL은 **초기화 시 백엔드 선택**과 **호출 시 동적 비용 라우팅**을 분리해 동작합니다.

1. **하드웨어 프로빙 및 백엔드 우선순위 확정** *(프로세스당 1회 지연 초기화, 최초 `std.par` 호출 시)*
   - 환경 변수(`AVOCET_BACKEND=cpu|cuda|metal|vulkan`)가 지정되어 있으면 우선 적용합니다.
   - 미지정 시 `CUDA → Metal → Vulkan(SPIR-V) → CPU SIMD` 순으로 동적 로딩을 시도하고, VRAM 크기, UMA(통합 메모리) 여부, 스레드 블록 한계를 `DeviceCaps` 구조체에 캐싱합니다.
2. **연산 비용 및 데이터 위치 평가 (Cost-Based Routing)**
   - 매니페스트의 연산 복잡도와 입력 버퍼 크기(bytes), 현재 메모리 상주 위치(Host vs Device)를 계산합니다.
   - 데이터가 이미 GPU에 있거나 연산량이 임계치(기본값: **이산 GPU 약 64KB**, **UMA 약 16KB** 이상)를 넘으면 GPU 경로를, 소규모 작업이면 CPU SIMD 경로로 즉시 우회합니다.
3. **커널 모듈 JIT 컴파일 및 파이프라인 캐싱**
   - 선택된 백엔드의 내장 바이트코드(PTX/SPIR-V/MSL)를 커널 ID 기준으로 최초 1회 드라이버에 컴파일해 해시 캐시에 등록합니다. 이후 동일 커널 호출은 캐시된 핸들로 **0.01ms 이내**에 디스패치됩니다.
4. **비동기 메모리 동기화 및 스트림 실행**
   - 입력 버퍼가 `HostDirty` 상태면 비동기 DMA 스트림으로 디바이스에 전송한 뒤 커널을 큐에 적재합니다. 연속된 `std.par` 호출은 호스트 대기 없이 동일 GPU 스트림에서 파이프라이닝됩니다.
5. **안전한 CPU 폴백 및 상태 복구** *(드라이버 리셋 또는 VRAM OOM 발생 시)*
   - GPU 할당 실패(OOM)나 런타임 장치 오류가 발생하면 해당 연산을 중단시키지 않고 입력 버퍼를 호스트로 회수한 뒤 CPU SIMD 커널로 자동 재실행합니다(엄격 모드 `--strict-gpu` 활성화 시 `Result<T, HalError>` 반환).

---

## 3. 이기종 통합 메모리 및 Perceus 연동 아키텍처

Avocet의 값 의미론(MVS)과 Perceus 참조 카운팅을 CPU·GPU 간에 끊김 없이 연결하기 위해, `std.par` 대상 버퍼는 이중 상태 머신(`HalBuffer`)으로 관리됩니다.

### 3.1. 버퍼 상주 상태 (Residency State) 전이

외부 코드에서는 일반 배열(`[f32]`)처럼 보이지만, 내부 64비트 Perceus 헤더와 연결된 메타데이터가 메모리의 최신 위치를 추적합니다.

| 상태 | 의미 | CPU 읽기/쓰기 시 동작 | GPU 커널 실행 시 동작 |
| :--- | :--- | :--- | :--- |
| `HostOnly` | 일반 CPU 힙/스택 메모리 | 즉시 접근 (오버헤드 0) | GPU 할당 후 H2D 전송 → `Synced` |
| `DeviceOnly` | GPU 커널이 생성한 최신 결과 | D2H 전송 후 접근 → `Synced` | 즉시 접근 (전송 0) |
| `Synced` | CPU·GPU 양쪽 데이터가 동일 | 읽기 즉시 / 쓰기 시 `HostOnly` | 읽기 즉시 / 쓰기 시 `DeviceOnly` |
| `Unified (UMA)` | Apple Silicon / 내장 GPU 공유 메모리 | **제로 카피 직접 접근** | **제로 카피 직접 접근** |

### 3.2. 아키텍처별 메모리 최적화 전략

- **Apple Silicon (Metal) 및 UMA 환경**: `MTLResourceStorageModeShared` 페이지 정렬 버퍼를 할당해 CPU와 GPU가 동일한 물리 주소를 공유합니다. H2D/D2H 복사 단계 자체가 완전히 생략됩니다.
- **이산 GPU (CUDA / Vulkan)**: HAL 내부에 2의 거듭제곱 슬랩 기반 **VRAM 풀(Sub-Allocator)**과 **Pinned Host Staging Pool**을 상주시켜, Perceus가 `rc == 1` 객체를 `drop_reuse`할 때 VRAM 주소를 그대로 제자리 재사용(**GPU FBIP**)합니다.
- **FFI 및 DLPack 직결**: `HalBuffer`가 `DeviceOnly` 또는 `Synced` 상태일 때 `to_dlpack()`을 호출하면, Perceus 헤더의 `flags.pinned = 1`을 켜고 디바이스 포인터만 PyTorch·JAX로 즉시 넘깁니다.

---

## 4. 백엔드 드라이버 추상화 인터페이스 (HAL VTable)

새로운 가속기(NPU, ROCm, WebGPU 등)를 추가할 때 컴파일러 본체를 수정하지 않도록, 모든 백엔드는 **8개의 핵심 함수**로 구성된 단일 VTable만 구현합니다.

```rust
// Avocet HAL 내부 백엔드 추상화 인터페이스 (C ABI 호환)
pub struct HalBackendVTable {
    pub name: *const u8,                        // "cuda", "metal", "vulkan", "cpu_simd"
    pub probe: fn() -> Option<DeviceCaps>,      // 드라이버 동적 탐지 및 장치 스펙 반환

    // 메모리 및 슬랩 풀 관리
    pub alloc_dev: fn(bytes: usize, align: usize) -> Result<DevPtr, HalError>,
    pub free_dev: fn(ptr: DevPtr),
    pub memcpy_async: fn(dst: AnyPtr, src: AnyPtr, bytes: usize, kind: CopyKind, stream: StreamId),

    // 커널 로딩 및 비동기 실행
    pub load_module: fn(blob: &[u8]) -> Result<ModuleHandle, HalError>,
    pub launch_kernel: fn(
        kernel: KernelHandle,
        grid: [u32; 3],
        block: [u32; 3],
        args: &[*const u8],
        stream: StreamId,
    ) -> Result<(), HalError>,
    pub sync_stream: fn(stream: StreamId) -> Result<(), HalError>,
}
```

---

## 5. 관측 가능성(Observability) 및 바이브 코딩 연동

- **실행 추적 플래그 (`AVOCET_HAL_TRACE=1`)**: 각 커널의 선택 백엔드, 전송 바이트, 실행 시간, 폴백 사유를 구조화된 JSON 라인으로 출력합니다.
- **MCP 프로파일링 도구 (`avocet_profile_hal`)**: AI 에이전트가 성능 병목을 최적화할 때 호출하면, HAL 트레이스를 분석해 *"원소 수 부족으로 CPU 라우팅됨"*, *"루프 내부 호스트 읽기로 인해 매 반복마다 D2H 핑퐁 발생"* 같은 원인과 코드 수정 패치를 AI-JSON 형태로 반환합니다.
