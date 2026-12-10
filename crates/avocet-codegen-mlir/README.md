# `avocet-codegen-mlir`

Phase 3+용 Release 및 이기종(CPU SIMD, WASM/WASI 0.2, CUDA/PTX, SPIR-V) 최적화 백엔드 크레이트입니다.

CLI의 기본 `mlir` 기능이 이 백엔드를 사용합니다.

## 주요 역할

- 전용 `avocet` MLIR 다이얼렉트 정의, Rust에서의 구조 검증과 텍스트 방출, 외부 `mlir-opt`를 통한 선택 검증
- 5단계 점진적 하강 파이프라인(MIR → `avocet` MLIR → Bufferization → Kernel Outlining → Target Lowering → Fat Binary)
- GPU 커널 내 동적 RC 금지 정적 검증(`E5010: dynamic_rc_in_kernel`)
  - 소스 수준 검사는 `avocet-mir`의 `kernel_safety` 패스가 담당합니다.
  - 이 크레이트는 아웃라이닝 시 커널 본문에 Perceus 연산이 남아 있으면 거부합니다.
- GPU 커널 아웃라이닝과 장치 코드 생성 (Week 44)
  - `gpu_outline.rs`: `avocet.par_map`을 `gpu.module @avocet_kernels`의 `gpu.func ... kernel`로 분리합니다.
    - 원소당 스레드 하나를 쓰고 `gid < n`으로 보호하며, 블록 크기는 256입니다.
    - 호스트 연산은 `avocet.gpu.launch`로 바꾸고, 쓰이지 않게 된 클로저 객체를 제거합니다.
  - `gpu_nvptx.rs`: NVVM LLVM IR(`nvptx64-nvidia-cuda`)과 PTX 7.0(`sm_52`)을 생성합니다.
    - `llc`나 `ptxas`가 설치되어 있으면 NVVM IR을 PTX로, PTX를 CUBIN으로 컴파일할 수도 있습니다.
  - `gpu_spirv.rs`: 커널마다 SPIR-V 1.3 `GLCompute` 바이너리를 생성하고, 구조 검증기와 Metal Shading Language 생성기를 포함합니다.
  - 부동소수점 연산을 FMA로 합치지 않으므로(PTX `.rn`, SPIR-V `NoContraction`) 결과가 CPU와 비트 단위로 같습니다.
  - CLI: `avocet emit-mlir --gpu`, `--emit-ptx`, `--emit-nvvm`, `--emit-spirv`, `--emit-msl`
- WASI 0.2 Component Model용 WIT 명세 자동 생성

## 네이티브 Release

`avocet build --release`와 `avocet run --release`는 실행 가능한 LLVM 하강이 있는 단일 모듈을 선택합니다. 현재 범위는 `i64`, `bool`, 문자열 리터럴, `[i64]` 힙 리스트와 이 타입의 지원 연산을 포함합니다. 리스트에는 런타임의 할당, 인덱스 접근, 참조 계수와 `avocet_cow_list`를 사용합니다. `AVOCET_LLVM_CLANG`으로 `clang` 또는 `llc` 실행 파일을 지정할 수 있습니다.

미지원 연산, 다중 패키지, GPU 팻 바이너리, 명시적 크로스 타깃, LLVM 도구 부재에는 이유를 경고하고 Cranelift로 폴백합니다. LLVM을 선택한 빌드의 `--emit-llvm-ir`에는 실제로 컴파일된 IR이 저장됩니다. 폴백 빌드에서 같은 옵션은 MLIR 분석용 IR을 저장합니다. 분석 IR에는 실험적인 연산과 `noalias` 주석이 포함될 수 있으며, 실행 IR에서 런타임 RC 호출에 영향을 받는 포인터 속성은 보수적으로 생략합니다.

## 관련 문서

- [RFC-0003: MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처](../../docs/rfcs/0003-backend-mlir-llvm.md)
- [RFC-0005: Avocet HAL 이기종 런타임](../../docs/rfcs/0005-avocet-hal-runtime.md)
