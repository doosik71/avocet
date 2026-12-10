# RFC-0003: MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처

- **상태**: Frozen (Phase 1 — `v0.1.0-alpha.2`)
- **관련 크레이트**: `avocet-mir`, `avocet-codegen-cranelift`, `avocet-codegen-mlir`, `runtime/avocet-hal`

## 개요

Avocet의 백엔드는 단일 중간 표현(**Avocet MIR**)에서 출발해 개발 속도를 위한 **Cranelift 경로**와 이기종 최고 성능을 위한 **MLIR + LLVM 경로**로 이원화됩니다.

특히 Avocet의 가변 값 의미론(MVS)과 계약(`requires`/`invariant`)은 MLIR 최적화에 결정적인 이점을 제공합니다. 포인터 에일리어싱이 원천 차단되어 컴파일러가 `noalias` 속성을 자동 보장받을 수 있고, 계약 조건을 MLIR의 범위 메타데이터로 내려보내 CPU의 SIMD 벡터화와 GPU 커널 퓨전(Fusion) 효율을 극대화할 수 있습니다.

---

## 1. 듀얼 백엔드 전략 (Debug vs. Release)

| 빌드 모드 | 파이프라인 경로 | 주요 목표 | 지원 타깃 |
| :--- | :--- | :--- | :--- |
| **Debug** (`avocet check` / `run`) | Avocet MIR → **Cranelift** | 밀리초 단위 증분 컴파일, AI-JSON 검증 루프 가속 | 호스트 CPU (x86_64, ARM64), WASM |
| **Release** (`avocet build --release`) | Avocet MIR → **MLIR → LLVM / SPIR-V** | C급 실행 속도, 이기종 단일 바이너리(Fat Binary) 생성 | CPU, WASM(WASI 0.2), CUDA, SPIR-V(Vulkan/Metal/WebGPU) |

Week 57에서 네이티브 Release의 구현을 Rust MLIR 표현과 텍스트 방출로 확정했습니다. 내장 검증기가 SSA와 다이얼렉트를 검사하고, 외부 `mlir-opt --allow-unregistered-dialect`를 사용해 방출 텍스트를 추가로 검증할 수 있습니다. 지원되는 호스트 프로그램은 외부 LLVM 도구가 오브젝트로 컴파일하고 시스템 링커가 Avocet 런타임을 연결합니다. 실행 가능한 IR과 분석용 IR의 범위는 [백엔드 문서](../../crates/avocet-codegen-mlir/README.md)에 정리했습니다.

---

## 2. 전용 `avocet` MLIR 다이얼렉트 설계

Avocet MIR을 곧바로 저수준 LLVM IR로 내리면 소유권, 계약, 병렬 의도 같은 고수준 의미 정보가 소실됩니다. 이를 보존하기 위해 최상위 MLIR 다이얼렉트인 `avocet`을 정의합니다.

| 연산 그룹 | 핵심 MLIR 연산(Op) | 역할 및 최적화 효과 |
| :--- | :--- | :--- |
| **Perceus 메모리** | `avocet.dup`, `avocet.drop_reuse`, `avocet.alloc_at` | RC 상쇄(Elision), 제자리 갱신(FBIP) 결합 후 `memref`/`llvm` 할당으로 하강 |
| **계약 및 불변식** | `avocet.assume`, `avocet.assert` | `requires` 조건을 정적 범위 힌트로 변환해 루프 경계 검사(Bounds Check) 제거 |
| **데이터 병렬** | `avocet.par_map`, `avocet.par_reduce` | 값 기반 병렬 연산을 `linalg` / `tensor` 다이얼렉트로 변환해 GPU·SIMD로 분기 |
| **구조적 동시성** | `avocet.task.scope`, `avocet.task.spawn` | 스레드 경계 통과 시 객체 헤더 `kind` 비트를 원자적(`01`)으로 승격하는 패스 삽입 |

---

## 3. 5단계 점진적 하강 (Progressive Lowering) 파이프라인

1. **Avocet MIR → `avocet` MLIR 다이얼렉트 변환** *(프론트엔드 타입·Aliasing·계약 검증 완료 직후)*
   - Avocet MIR의 함수, 구조체, Perceus 재사용 토큰, `requires` 계약을 `avocet` 및 표준 `arith`/`scf`/`tensor` 다이얼렉트로 1:1 매핑합니다. 이 단계까지 타깃 하드웨어 의존성은 0%입니다.
2. **고수준 의미 최적화 및 원샷 버퍼화(Bufferization)**
   - `avocet.assume` 정보를 활용해 배열 경계 검사를 제거하고, 연속된 `avocet.par_map` 연산을 단일 루프로 융합(Loop Fusion)합니다.
   - MLIR의 **One-Shot Bufferization**을 적용해 값 의미론 기반 텐서·슬라이스를 불필요한 복사 없이 `memref` 메모리 버퍼로 변환합니다.
3. **호스트·디바이스 분할 (Kernel Outlining)** *(GPU 타깃 활성화 시에만 수행)*
   - 병렬 계산 블록을 별도의 `gpu.module`로 분리(Outlining)합니다.
   - 커널 내부에 동적 힙 RC(`avocet.dup`/`drop`)나 시스템 콜이 없는지 정적 검증(`E5010`)하고, 호스트 코드에는 버퍼 전송 및 커널 런치 호출(`gpu.launch_func`)을 자동 삽입합니다.
4. **타깃별 다이얼렉트 하강 (Target Lowering)**
   - **CPU**: `vector` → `llvm`
   - **WebAssembly**: `llvm` (WASI 선형 메모리)
   - **GPU**: `nvvm` (NVIDIA) 또는 `spirv` (Vulkan·WebGPU·Metal)
5. **기계어 방출 및 팻 바이너리(Fat Binary) 패키징**
   - LLVM 백엔드가 네이티브 오브젝트, WASM 컴포넌트, PTX/CUBIN, SPIR-V 바이너리를 생성합니다.
   - 최종 링커는 호스트 실행 파일 내부에 GPU 커널 바이너리와 런타임 디스패치 테이블(Avocet HAL)을 내장해 단일 배포 파일을 완성합니다.

---

## 4. 타깃별 컴파일 아키텍처 상세

### 4.1. CPU (x86_64, ARM64, RISC-V)

- **하강 경로**: `avocet + linalg` → `affine` → `scf + vector` → `llvm` → LLVM Machine Code
- **자동 벡터화 극대화**: MVS 규칙 덕분에 `mut` 매개변수와 읽기 전용 매개변수의 메모리 영역이 겹치지 않음(`noalias`)이 보장됩니다. MLIR `vector` 다이얼렉트가 타깃 아키텍처에 맞춰 AVX-512, ARM NEON, RISC-V RVV 명령어로 루프를 자동 벡터화합니다.
- **Perceus 런타임**: 8바이트 객체 헤더의 비원자적 경로(`kind = 00`)가 기본 적용되어 단일 스레드 루프에서 캐시 락 비용 없이 동작합니다.

### 4.2. WebAssembly (WASM32/64 + WASI 0.2)

- **하강 경로**: `avocet` → `scf + memref` → `llvm (wasm32-wasip2)` → WASM Component
- **제로 오버헤드 RC**: 기본 WASM 실행 환경은 단일 스레드이므로 스레드 승격 패스를 생략하고 모든 RC 연산을 순수 비원자적 정수 연산으로 고정합니다.
- **WIT 자동 생성**: Avocet의 `pub struct`, `pub enum`, `pub fn` 시그니처는 포인터나 라이프타임이 없는 순수 값 타입이므로 WASI Component Model의 **WIT(WebAssembly Interface Types)** 명세로 손실 없이 자동 변환됩니다.

### 4.3. GPU (NVIDIA CUDA/PTX 및 크로스벤더 SPIR-V)

- **GPU 안전 서브셋 강제**: 병렬 커널(`std.par.map` 등) 내부에서는 스칼라 값, 고정 크기 배열, 읽기/쓰기 전용 `memref` 뷰만 허용됩니다. 힙 객체 할당이나 동적 문자열 생성이 감지되면 컴파일 타임에 AI-JSON 에러(`E5010: dynamic_rc_in_kernel`)를 반환합니다.
- **이중 GPU 백엔드**:
  - **NVIDIA 경로**: `gpu` → `nvvm` → LLVM NVPTX → PTX / CUBIN
  - **크로스벤더 경로**: `gpu` → `spirv` → SPIR-V 바이너리 (Vulkan, WebGPU 직접 실행 및 Apple Metal용 MSL 자동 변환)
- **런타임 하드웨어 추상화 계층(Avocet HAL)**: 실행 시점에 호스트 환경의 가용 장치를 감지해 `CUDA → Metal → Vulkan → CPU SIMD 폴백` 순으로 자동 디스패치합니다.

---

## 5. 단일 코드의 MLIR 변환 예시

### 5.1. Avocet 원본 코드 (하드웨어 무관 단일 코드)

```avocet
// requires 계약으로 배열 길이가 동일함을 컴파일러에 보장
pub fn scale_add(a: [f32], b: [f32], alpha: f32) -> [f32]
    requires a.len == b.len
{
    return std.par.zip_map(a, b, |x, y| alpha * x + y)
}
```

### 5.2. 1차 변환: `avocet + linalg` MLIR (타깃 독립적)

```mlir
func.func @scale_add(%a: tensor<?xf32>, %b: tensor<?xf32>, %alpha: f32) -> tensor<?xf32> {
  %dim_a = tensor.dim %a, %c0 : tensor<?xf32>
  %dim_b = tensor.dim %b, %c0 : tensor<?xf32>
  // requires 계약이 정적 가정(assume)으로 변환 -> 내부 루프 경계 검사 제거
  %eq = arith.cmpi eq, %dim_a, %dim_b : index
  avocet.assume %eq

  %init = tensor.empty(%dim_a) : tensor<?xf32>
  %res = linalg.generic {
    indexing_maps = [affine_map<(d0) -> (d0)>, affine_map<(d0) -> (d0)>, affine_map<(d0) -> (d0)>],
    iterator_types = ["parallel"]
  } ins(%a, %b : tensor<?xf32>, tensor<?xf32>) outs(%init : tensor<?xf32>) {
  ^bb0(%x: f32, %y: f32, %out: f32):
    %mul = arith.mulf %alpha, %x : f32
    %add = arith.addf %mul, %y : f32
    linalg.yield %add : f32
  } -> tensor<?xf32>
  return %res : tensor<?xf32>
}
```

### 5.3. 타깃별 최종 분기 결과 (요약)

- **CPU 타깃 (`--target=x86_64`)**: `linalg.generic`이 `vector.fma`(Fused Multiply-Add) 8-wide/16-wide SIMD 루프로 타일링되어 단일 스레드 또는 스레드 풀에서 실행됩니다.
- **GPU 타깃 (`--target=gpu-spirv` / `cuda`)**: `linalg.generic`이 `gpu.launch` 블록으로 아웃라이닝되어 각 요소 연산이 스레드 인덱스(`gpu.thread_id x`)에 매핑되고, `a`의 참조 카운트가 1이라면 `init` 새 할당 없이 `a` 버퍼에 제자리 덮어쓰기(FBIP)까지 자동 적용됩니다.

---

## 6. 구현 우선순위 및 공학 리스크 제어

| 구현 단계 | 활성화 범위 | 검증 지표 |
| :--- | :--- | :--- |
| **1단계 (MVP)** | Avocet MIR → Cranelift (CPU Debug) | 1만 줄 기준 증분 빌드 100ms 미만 |
| **2단계 (코어 Release)** | `avocet` → `scf`/`memref` → `llvm` (CPU + WASM) | C(`-O3`) 대비 벤치마크 90~100% 성능 달성 |
| **3단계 (벡터·병렬)** | `linalg` → `affine` → `vector` (SIMD 자동화) | 수치 연산 루프에서 수동 SIMD 코드와 동등 처리량 |
| **4단계 (이기종 GPU)** | `gpu` → `spirv` + `nvvm` + Avocet HAL 패키징 | 단일 바이너리로 CUDA/Vulkan/CPU 폴백 무중단 실행 |
