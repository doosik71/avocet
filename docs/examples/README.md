# Avocet 예제

튜토리얼의 코드 블록을 `.avo` 파일로 바로 실행할 수 있습니다. 재귀, 패턴 가드, 가변 메서드, 수치 계산처럼 개별 기능을 살펴보는 예제에도 인라인 테스트가 있습니다. 아래 명령은 저장소 루트에서 실행합니다. [컴파일러 준비](../tutorials/01-getting-started.md)

```sh
avocet check docs/examples/tutorials/hello.avo
avocet test docs/examples/tutorials/hello.avo
avocet run docs/examples/tutorials/hello.avo
```

테스트 하나가 통과하고 `run`은 `Hello, Avocet!`을 출력합니다. 다른 파일의 테스트도 `avocet test <파일 경로>`로 실행할 수 있습니다. 표에 출력이 적힌 예제는 `avocet run <파일 경로>`로도 실행할 수 있습니다.

## 튜토리얼 파일

| 장 | 소스 | 확인할 기능 |
| --- | --- | --- |
| [01. 첫 프로그램](../tutorials/01-getting-started.md) | [hello.avo](tutorials/hello.avo) | `main`, 출력, 인라인 테스트 |
| [02. 값과 타입](../tutorials/02-values-and-types.md) | [values.avo](tutorials/values.avo) | 상수, `let mut`, 숫자 변환과 문자열 보간 |
| [03. 함수와 제어 흐름](../tutorials/03-functions-and-control-flow.md) | [control.avo](tutorials/control.avo) | 값으로 쓰는 `if`, `while`, `for` |
| [04. 컬렉션과 데이터 모델](../tutorials/04-collections-and-data.md) | [inventory.avo](tutorials/inventory.avo) | 리스트 갱신, 튜플, 기본 필드값, 열거형 |
| [05. 값의 부재와 실패](../tutorials/05-option-and-result.md) | [outcomes.avo](tutorials/outcomes.avo) | `Some`과 `none`, `Result`, `?`와 `??` |
| [06. 가변 값 의미론](../tutorials/06-mutable-value-semantics.md) | [values-in-motion.avo](tutorials/values-in-motion.avo) | 독립적인 값과 `mut` 인자 |
| [07. 계약과 자원 정리](../tutorials/07-contracts-and-defer.md) | [withdrawal.avo](tutorials/withdrawal.avo) | 사전·사후 조건, `old`, `defer`의 실행 순서 |
| [08. 제네릭과 트레이트](../tutorials/08-generics-and-traits.md) | [generic-report.avo](tutorials/generic-report.avo) | 타입 추론, 트레이트 구현과 제약 |
| [09. 모듈과 패키지](../tutorials/09-modules-and-packages.md) | [라이브러리](packages/pricing/src/lib.avo), [호출 프로그램](packages/checkout/src/main.avo) | `pub`, 별칭 임포트, 로컬 의존성 |
| [10. 진단과 네이티브 빌드](../tutorials/10-diagnostics-and-builds.md) | [오류가 있는 소스](diagnostics/diagnostic.avo), [수정한 소스](recipes/08-explicit-conversion.avo) | AI-JSON 진단, 명시적 변환, 네이티브 실행 |

## 기능별 실습

| 예제 | 확인할 동작 | `run` 출력 |
| --- | --- | --- |
| [01. 재귀](recipes/01-recursion.avo) | 팩토리얼의 종료 조건과 `i64`에 들어가는 입력 범위 | `6! = 720` |
| [02. 이진 탐색](recipes/02-binary-search.avo) | 정렬된 리스트의 탐색 구간과 `i64?` 반환 | |
| [03. 가변 메서드](recipes/03-mutable-methods.avo) | `mut self`로 재고 갱신, 예약 실패 후 기존 값 확인 | |
| [04. 패턴 가드](recipes/04-match-guards.avo) | 같은 열거형 변형을 값의 범위에 따라 분기 | |
| [05. 문자열 검색](recipes/05-string-queries.avo) | 리스트 순회와 `starts_with`·`contains` 조합 | |
| [06. 벡터 내적](recipes/06-dot-product.avo) | 길이 계약, 인덱스 순회, 부동소수점 누적 | `dot=21` |
| [07. 주문 견적](recipes/07-order-quote.avo) | 구조체 리스트, 항목 검증, 오류 전파와 메시지 생성 | `total=19` |
| [08. 명시적 숫자 변환](recipes/08-explicit-conversion.avo) | `i64`에서 `f64`로 변환, Debug·Release 출력 비교 | `3` |
| [09. 텍스트 보고서](recipes/09-text-report.avo) | `split`·`trim`·`parse_int`로 레코드 파싱, `sort_by`·`map`·`fold`, 서식 지정자로 열 맞춤, `Pool`의 무효 핸들 | `total=26 max=12` 등 9줄 |
| [10. 아레나 순환 연결](recipes/10-arena-cycle.avo) | `Pool<Node>`와 `Id<Node>`로 순환 연결 표현, 제거 후 슬롯 재사용과 세대 증가 | `cycle sum=40` |
| [11. 파일 보고서](recipes/11-file-report.avo) | `std.fs`로 임시 디렉터리에 CSV 로그 쓰기·읽기·정리, `std.path`로 경로 조합, `std.time`으로 `Duration` 비교와 실행 시간 측정 | `missing=NotFound` 등 5줄 |
| [12. 구조적 동시성](recipes/task-scope.avo) | `task.scope` 안에서 두 태스크를 실행하고 `await`로 결과 합산 | `42` |
| [13. 대시보드 API](recipes/13-fetch-dashboard.avo) | 루프백 HTTP 서버에 프로필과 알림을 동시에 요청하고 JSON 구조체로 역직렬화 | `/profile /alerts` |
| [14. 사용자 등록](recipes/14-register-user.avo) | 풀에서 연결을 빌리고 트랜잭션에서 행 리터럴을 바인딩해 삽입 | `registered user 1` |
| [15. 루프백 HTTP 서버](recipes/15-loopback-server.avo) | 200과 404 응답을 3회씩 보낸 뒤 `GET /stop`을 받으면 연결을 닫고 종료 | `127.0.0.1:<포트>` |

내적 예제를 Release 경로로도 실행할 수 있습니다.

```sh
avocet run docs/examples/recipes/06-dot-product.avo --release
```

## C 라이브러리 직접 호출 (FFI)

[sqlite_query.avo](ffi/sqlite_query.avo)는 바인딩 파일 없이 `use c "sqlite3.h"`로 SQLite를 호출합니다. 버전을 조회하고, 메모리 DB에 테이블을 만들어 행을 넣은 뒤 `prepare_v2`·`step`·`column_*`로 집계합니다. `-I`에 `sqlite3.h`가 있는 디렉터리를, `-l`에 링크할 라이브러리를 지정합니다.

```sh
avocet test docs/examples/ffi/sqlite_query.avo -I <sqlite3.h 디렉터리> -l sqlite3
avocet run docs/examples/ffi/sqlite_query.avo -I <sqlite3.h 디렉터리> -l sqlite3
```

Windows에서는 Windows SDK의 `um/winsqlite/winsqlite3.h`를 `sqlite3.h`라는 이름으로 복사해 그 디렉터리를 `-I`에 지정하고 `-l winsqlite3`를 사용합니다. `run`은 `sqlite <버전>`, `total score = 100`, `best player = grace`를 출력합니다.

## Python 직접 호출 (NumPy)

[numpy_normalize.avo](ffi/numpy_normalize.avo)는 바인딩 파일 없이 `use py "numpy"`로 NumPy를 호출합니다. `py.as_buffer`로 Avocet 리스트를 복사 없이 NumPy에 넘겨 평균과 표준편차를 구하고, 원소별 정규화는 Avocet에서 실행합니다. 호출의 타입은 NumPy가 함께 배포하는 `.pyi` 스텁으로 검사합니다.

[writable_buffer.avo](ffi/writable_buffer.avo)는 `py.as_writable_buffer`로 만든 스냅샷을 Python에서 수정하고 원본 Avocet 리스트의 값이 보존되는지 검증합니다.

```sh
AVOCET_PYTHON=<NumPy가 설치된 python 경로> avocet test docs/examples/ffi/numpy_normalize.avo
AVOCET_PYTHON=<NumPy가 설치된 python 경로> avocet run docs/examples/ffi/numpy_normalize.avo
```

`run`은 Python 버전, 원소 수 `8`과 정규화한 원소 `[-1.5, -0.5, -0.5, -0.5, 0, 0, 1, 2]`를 줄마다 출력합니다. CPython은 링크하지 않고 실행 시 로드하므로, 가상 환경의 python을 `AVOCET_PYTHON`에 지정하면 그 환경의 패키지를 사용합니다. [원소별 정규화](ffi/normalize_value.avo)는 평균과 표준편차를 매개변수로 받아 네이티브와 Wasmtime에서 실행할 수 있습니다.

## PyTorch와 DLPack

[torch_dlpack.avo](ffi/torch_dlpack.avo)는 호스트 리스트를 CPU DLPack 객체로 넘겨 PyTorch에서 GELU를 실행한 뒤 값을 되가져옵니다. 인라인 테스트는 PyTorch 텐서를 재인계할 때 데이터 포인터가 유지되는지 확인합니다. CUDA 텐서는 `std.tensor`에서 장치를 명시적으로 선택합니다. [텐서 API](../../stdlib/std/tensor.md)

```powershell
$env:AVOCET_PYTHON = "<PyTorch가 설치된 환경의 python.exe>"
$env:AVOCET_HAL_TRACE = "1"
avocet run docs/examples/ffi/torch_dlpack.avo 2> hal-trace.jsonl
avocet test docs/examples/ffi/torch_dlpack.avo
```

MCP의 `avocet_profile_hal`에 `hal-trace.jsonl` 내용을 `trace` 인자로 전달하면 백엔드별 전송량과 폴백 사유를 확인할 수 있습니다.

## GPU 커널 (PTX · SPIR-V · Metal)

[scale_add.avo](gpu/scale_add.avo)의 `std.par.zip_map` 커널 하나에서 NVIDIA PTX, Vulkan·WebGPU용 SPIR-V, Metal 소스를 생성합니다.

```sh
avocet emit-mlir docs/examples/gpu/scale_add.avo --emit-ptx scale_add.ptx --emit-spirv scale_add.spv --emit-msl scale_add.metal
```

`avocet build --fat docs/examples/gpu/scale_add.avo`를 실행하면 같은 커널을 네이티브 실행 파일에 내장합니다. 생성된 실행 파일은 원소 수 `4`와 결과 `[2.5, 4.5, 6.5, 8.5]`를 한 줄씩 세 번 출력합니다. GPU 드라이버가 없으면 CPU 경로로 실행합니다. [원소별 CPU 기준 계산](gpu/scale_add_cpu.avo)은 Wasmtime에서도 호출할 수 있습니다.

`emit-mlir`은 커널 이름을 stderr에, `gpu.module @avocet_kernels`가 포함된 MLIR을 stdout에 출력합니다. CUDA 또는 Vulkan을 지정하고 `avocet run --strict-gpu docs/examples/gpu/scale_add.avo`를 실행하면 작은 예제도 GPU로 보냅니다.

## 공개 예제와 데모 타깃 검증

Linux x86_64에서 NumPy·Wasmtime이 설치된 Python, `clang` 또는 `llc`, SQLite와 Vulkan을 준비합니다. 아래 명령은 튜토리얼과 레시피를 검사하고 내장 테스트를 실행한 뒤 Debug와 Release로 빌드합니다. `main`을 제공하는 예제는 실행 결과도 확인합니다.

```sh
cargo build --locked -p avocet-cli -p avocet-rt
python -B tests/verify_freeze_examples.py target/debug/avocet
```

HTTP 데모는 `/health`의 `200 ready`와 `/missing`의 `404 not found`를 세 번씩 받아 서버의 정상 종료를 확인합니다. NumPy와 GPU 데모는 원소 수와 각 값을 절대 오차 `1e-6`으로 비교합니다. 이식 가능한 계산은 네이티브 LLVM Release와 Wasmtime의 WIT 내보내기로도 검증합니다. CI는 lavapipe를 소프트웨어 Vulkan으로 기록하며 `--strict-gpu` 실행의 HAL 로그에서 GPU 디스패치 세 건을 확인합니다. 검증 로그에 타깃, 백엔드, 반복 횟수와 결과를 남깁니다. [마일스톤의 타깃 계약](../milestone.md#세-데모의-타깃-계약)

로컬에서 lavapipe로 재현하려면 `VK_ICD_FILENAMES`에 설치된 `lvp_icd*.json`의 경로를 지정하고 `AVOCET_VULKAN_ALLOW_SOFTWARE=1`로 실행합니다.

## 로컬 패키지 실습

두 패키지의 매니페스트가 준비되어 있습니다. `checkout`은 `../pricing`의 공개 함수 `quote`를 사용합니다. 아래 명령으로 잠금 파일을 생성하고 라이브러리와 호출 프로그램을 확인합니다.

```sh
avocet pkg lock --manifest-path docs/examples/packages/checkout/Avocet.toml
avocet pkg lock --check --manifest-path docs/examples/packages/checkout/Avocet.toml
avocet pkg tree --manifest-path docs/examples/packages/checkout/Avocet.toml
avocet test docs/examples/packages/pricing
avocet test docs/examples/packages/checkout
avocet run docs/examples/packages/checkout
```

의존성 트리에서 `checkout` 아래에 `pricing`이 표시되고, 프로그램은 `total=17`을 출력합니다. 생성된 `Avocet.lock`은 로컬 의존성의 절대 경로를 담으므로 예제 폴더에서 각자 생성합니다.

## API 문서와 로컬 레지스트리

`avocet doc`은 현재 패키지나 소스 파일의 공개 API를 HTML과 `llms.txt`로 만듭니다. `pub extern fn`으로 기록한 시그니처와 계약도 문서에 포함합니다. [외부 함수 선언](../spec/avocet-spec.ko.md#외부-함수-선언)

표준 라이브러리 전체 문서는 다음 명령으로 생성합니다.

```sh
avocet doc --stdlib --output target/doc
```

로컬 디렉터리 레지스트리에 패키지를 게시하고 정확한 버전을 의존성으로 추가할 수 있습니다.

```sh
avocet pkg publish --registry ../avocet-registry
avocet pkg add arithmetic --version 0.1.0 --registry ../avocet-registry
```

인덱스 형식과 게시 규칙은 [패키지 레지스트리 프로토콜](../package-registry.md)을 참고하세요.

## 진단 실습

다음 명령은 표의 진단을 내고 종료 코드 1을 반환합니다. 계약 위반은 `check`를 통과한 뒤 `test`가 해당 호출을 실행할 때 발생합니다.

| 소스 | 명령 | 기대 진단 |
| --- | --- | --- |
| [mixed-number.avo](diagnostics/mixed-number.avo) | `avocet check docs/examples/diagnostics/mixed-number.avo` | `E4001` 숫자 타입 불일치 |
| [shared-target.avo](diagnostics/shared-target.avo) | `avocet check docs/examples/diagnostics/shared-target.avo` | `E2041` 같은 변수에 겹치는 가변 접근 |
| [contract-failure.avo](diagnostics/contract-failure.avo) | `avocet test docs/examples/diagnostics/contract-failure.avo` | `E3012` 호출 시 사전 조건 위반 |
| [diagnostic.avo](diagnostics/diagnostic.avo) | `avocet check docs/examples/diagnostics/diagnostic.avo --error-format=ai-json` | `E4001`과 명시적 변환 패치 |

## 맵과 함수 값

| 소스 | 동작 | 명령 |
| --- | --- | --- |
| [map-lookup.avo](recipes/map-lookup.avo) | 문자열 키로 가격을 조회해 `9` 출력 | `avocet run docs/examples/recipes/map-lookup.avo` |
| [function-values.avo](recipes/function-values.avo) | 인수로 받은 람다를 호출해 `42` 출력 | `avocet run docs/examples/recipes/function-values.avo` |
