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

## GPU 장치 코드 방출

아웃라이닝에서 만든 스칼라 커널 표현을 PTX·SPIR-V·MSL 방출기가 직접 읽습니다. 그래서 GPU 드라이버와 기본 Avocet 도구만 있는 환경에서도 fat binary를 만들 수 있습니다. NVVM IR은 LLVM 도구를 사용하는 별도 경로이며, 런타임의 CUDA 합계와 행렬곱은 같은 HAL 실행 ABI를 사용하는 내장 PTX 커널입니다. Metal은 `f64`를 건너뜁니다.

조건식은 양쪽 값이 안전하게 선계산될 수 있을 때 `arith.select`로 변환합니다. 스칼라 비교, 정수 확대, 부호 있는 정수의 부동소수점 변환과 부동소수점 폭 변환을 장치에서도 하강합니다. CPU의 MLIR 퓨전은 이 연산을 단일 사용 `linalg.generic` 본문에 보존합니다. [텐서 입력 퓨전 예제](../../tests/tensor/fused.avo)

## WebAssembly와 WASI

`avocet build --target=wasm32-wasip2 -o demo.wasm <파일.avo>`는 코어 `demo.wasm`, 컴포넌트 `demo.component.wasm`, `demo.wit`를 생성합니다. Wasmtime의 Component API에서 WIT 인터페이스로 공개 함수를 호출하거나 `wasi:cli/run`으로 매개변수와 반환값이 없는 `main`을 실행할 수 있습니다. canonical ABI는 스칼라, 문자열, 리스트, 튜플, 레코드, 열거형, `Option`·`Result`를 지원하며 `mut` 매개변수의 변경 결과는 WIT 반환값에 포함됩니다. 맵, 함수 값, 제네릭 명명 타입, 값으로 전달하는 `()`는 컴포넌트 인터페이스에 내보낼 수 없습니다.

컴포넌트는 Preview 2 표준 출력과 `std.fs`, `std.path`, `std.time`을 지원합니다. 게스트에서 `fs.temp_dir()`가 반환하는 `/tmp`에 파일을 쓰려면 호스트가 디렉터리를 해당 경로로 미리 열어 주어야 합니다. 파일시스템·시간을 사용하는 빌드의 코어 파일은 컴포넌트가 제공하는 시스템 런타임을 가져옵니다. 이 경우 Wasmtime과 같은 Preview 2 호스트에서 `.component.wasm`을 실행합니다. [Wasmtime 호스트 예제](../../tests/wasm/host_component.py)

시스템 런타임의 소스를 변경하면 저장소 루트에서 다음 명령으로 번들 컴포넌트를 다시 빌드하고, 생성된 `target/avocet-wasi/wasm32-wasip2/release/avocet_wasi.wasm`을 `runtime/avocet-wasi/avocet_wasi.wasm`으로 복사합니다.

```sh
rustup target add wasm32-wasip2
cargo build --locked --release --target wasm32-wasip2 --target-dir target/avocet-wasi --manifest-path runtime/avocet-wasi/Cargo.toml
```

## 네이티브 Release

`avocet build --release`와 `avocet run --release`는 실행 가능한 LLVM 하강이 있는 단일 모듈을 선택합니다. 현재 범위는 `i64`, `bool`, 문자열 리터럴, `[i64]` 힙 리스트와 이 타입의 지원 연산을 포함합니다. 리스트에는 런타임의 할당, 인덱스 접근, 참조 계수와 `avocet_cow_list`를 사용합니다. `AVOCET_LLVM_CLANG`으로 `clang` 또는 `llc` 실행 파일을 지정할 수 있습니다.

미지원 연산, 다중 패키지, GPU 팻 바이너리, 명시적 크로스 타깃, LLVM 도구 부재에는 이유를 경고하고 Cranelift로 폴백합니다. LLVM을 선택한 빌드의 `--emit-llvm-ir`에는 실제로 컴파일된 IR이 저장됩니다. 폴백 빌드에서 같은 옵션은 MLIR 분석용 IR을 저장합니다. 분석 IR에는 실험적인 연산과 `noalias` 주석이 포함될 수 있으며, 실행 IR에서 런타임 RC 호출에 영향을 받는 포인터 속성은 보수적으로 생략합니다.

## 관련 문서

- [RFC-0003: MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처](../../docs/rfcs/0003-backend-mlir-llvm.md)
- [RFC-0005: Avocet HAL 이기종 런타임](../../docs/rfcs/0005-avocet-hal-runtime.md)
