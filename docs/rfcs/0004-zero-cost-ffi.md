# RFC-0004: 제로 코스트 C / Python FFI 아키텍처 및 메모리 Pinning 규칙

- **상태**: Frozen (Phase 1 — `v0.1.0-alpha.2`)
- **관련 크레이트**: `avocet-ffi`, `avocet-mcp`, `runtime/avocet-rt`

## 개요

Avocet의 제로 코스트 FFI(Foreign Function Interface)는 외부 언어와의 경계에서 데이터 직렬화·복사·래퍼 작성을 제거하는 동시에, Avocet의 가변 값 의미론(MVS)과 Perceus 메모리 안전성을 훼손하지 않도록 설계됩니다.

핵심은 컴파일러에 내장된 헤더 분석기(C용 `libclang`, Python용 `.pyi` 스텁/C-API 바인더)가 외부 심볼을 Avocet 타입으로 직접 투영하고, 64비트 객체 헤더의 **`pinned` 비트(62번 비트)**를 통해 외부 런타임과 메모리 수명을 정밀하게 동기화하는 것입니다.

| 구분 | C FFI (`use c`) | Python FFI (`use py`) |
| :--- | :--- | :--- |
| **인터페이스 추출** | 컴파일 타임 C 헤더(`.h`) 직접 파싱 | `.pyi` 타입 스텁 + CPython C-API 직접 바인딩 |
| **호출 오버헤드** | 0 (네이티브 ABI 직접 호출) | `PyObject_Vectorcall` 직접 호출 (IPC/직렬화 없음) |
| **대용량 데이터 공유** | 원시 포인터(`*const T`, `*mut T`) 제로 카피 | Buffer Protocol(PEP 3118) & DLPack(GPU) 제로 카피 |
| **Null / 예외 처리** | C 포인터 → `Ptr<T>?` 자동 매핑 | Python 예외 → `Result<T, PyError>` 자동 변환 |
| **메모리 보호** | 호출 스코프 자동 Pinning + `View<T>` 탈출 금지 | `Py_buffer` 수명 연동 Pinning + GIL 자동 스코프 |

---

## 1. 메모리 핀(Pinning) 4대 규칙 (Perceus 안전성 보장)

Perceus는 변수의 마지막 사용 직후 메모리를 즉시 해제하거나(`drop_reuse`) 제자리 덮어쓰기(FBIP)를 수행합니다. C나 Python이 Avocet 객체의 내부 주소를 들고 있는 동안 Perceus가 이 메모리를 재사용·해제하면 치명적인 UAF(Use-After-Free)가 발생합니다. 이를 막기 위해 4가지 핀 규칙을 강제합니다.

1. **규칙 1 — 스코프 자동 Pinning (`flags.pinned = 1`)**: Avocet의 슬라이스(`[T]`)나 문자열(`str`)을 FFI 함수에 인자로 넘기면, 컴파일러는 호출 직전에 64비트 객체 헤더의 62번 비트(`pinned`)를 `1`로 설정하고, `drop_reuse` 삽입 시점을 FFI 호출 반환 이후로 강제 지연시킵니다.
2. **규칙 2 — 핀 고정 중 재사용·이동 차단 (CoW 강제)**: C 함수나 Python 콜백이 다시 Avocet 함수를 역호출(Re-entrant Callback)해 핀 고정된 객체를 수정하려 할 경우, Perceus 런타임은 `pinned == 1`을 감지하고 제자리 덮어쓰기(Fast Path)를 차단한 뒤 새 메모리에 복사(Slow Path)합니다. 따라서 외부 언어가 들고 있는 원본 주소는 호출이 끝날 때까지 절대 변하지 않습니다.
3. **규칙 3 — 외부 메모리 탈출 금지 (`ffi.View<T>`)**: C나 Python이 소유한 메모리를 Avocet으로 가져올 때는 복사 없이 `ffi.View<T>`로 감쌉니다. `View<T>`는 Avocet의 2급 참조 규칙을 따르므로 구조체 필드에 저장하거나 함수 밖으로 반환할 수 없습니다. 외부 데이터를 오래 보관하려면 명시적으로 `.to_owned()`를 호출해 Avocet 힙으로 복사해야 합니다.
4. **규칙 4 — 비동기·장기 소유권 이전 (`ffi.PinGuard<T>`)**: C의 비동기 I/O(`io_uring`, 콜백 등)처럼 함수 반환 이후에도 외부 포인터가 살아 있어야 하는 경우, `ffi.pin(buf)`으로 명시적 가드(`PinGuard<T>`)를 생성합니다. 가드가 `defer`로 해제되거나 C 측 완료 콜백에서 `release()`가 호출되기 전까지 객체의 RC는 최소 1 이상과 `pinned = 1` 상태를 유지합니다.

---

## 2. C FFI 아키텍처: 래퍼 없는 헤더 직접 임포트

별도의 `extern "C"` 선언 블록을 수동으로 작성할 필요 없이, 컴파일러 프론트엔드에 통합된 경량 Clang 파서가 C 헤더의 구조체 레이아웃과 함수 시그니처를 Avocet AST로 직접 변환합니다.

### 2.1. 타입 및 안전성 자동 매핑

- **Null 안전성 강제**: C의 `T*` 반환값은 Avocet에서 자동으로 `ffi.Ptr<T>?`로 변환됩니다. `?` 또는 `??`로 Null 체크를 하지 않으면 컴파일 에러(`E6022: null_ptr_unchecked`)가 발생합니다.
- **문자열 제로 코스트 변환**: C 함수에 전달되는 문자열 리터럴 상수는 컴파일 타임에 `\0`을 붙여 정적 데이터 섹션에 배치합니다. 동적 문자열은 스택 버퍼(256바이트 이하)를 우선 사용해 힙 할당을 피합니다.
- **구조체 레이아웃**: C 헤더에서 가져온 구조체는 자동으로 C ABI 정렬(`c_layout`)이 적용되어 메모리 패딩 변환 없이 포인터를 그대로 넘길 수 있습니다.

### 2.2. C 헤더 직접 호출 예시 (SQLite3)

```avocet
// 별도 바인딩 파일 없이 C 헤더 직접 임포트
use c "sqlite3.h" as sqlite

pub fn query_version(db_path: str) -> Result<str, DbError> {
    let mut db: ffi.Ptr<sqlite.sqlite3>? = none

    // ffi 블록 내에서 C 함수 직접 호출 (db_path는 자동 Pinning 및 NUL 종료 처리)
    let rc = ffi { sqlite.sqlite3_open(db_path.as_c_str(), ffi.addr_of(db)) }
    let handle = db ?? return Err(DbError.OpenFailed(rc))

    // 정상 종료 및 에러 전파 시 모두 C 리소스 자동 해제
    defer ffi { sqlite.sqlite3_close(handle) }

    // C가 반환한 정적 문자열 포인터를 복사 없이 View로 읽기
    let raw_ver = ffi { sqlite.sqlite3_libversion() } ?? return Err(DbError.Unknown)
    let view: ffi.View<str> = ffi.c_str_view(raw_ver)

    // View는 함수 밖으로 반환 불가 -> 소유권이 있는 str로 복사 후 반환
    return Ok(view.to_owned())
}
```

---

## 3. Python FFI 아키텍처: C-API 직결 및 제로 카피 텐서

Python 생태계(NumPy, PyTorch, Pandas, SciPy)를 흡수하기 위해 Avocet은 임베디드 CPython 인터프리터와 **프로세스 내(In-Process) C-API 직결 방식**을 사용합니다.

### 3.1. Buffer Protocol (PEP 3118) 기반 제로 카피 공유

Avocet의 연속 배열(`[f32]`, `[u8]`)을 Python(NumPy)으로 넘길 때 데이터를 복사하지 않습니다.

1. Avocet 런타임이 해당 배열의 `ref_count`를 1 증가시키고 `flags.pinned = 1`로 설정합니다.
2. 배열의 데이터 포인터, 길이, 스트라이드를 담은 경량 `AvocetPyBuffer` 객체를 Python의 `memoryview` / `np.asarray()`에 직접 전달합니다.
3. Python 가비지 컬렉터가 해당 뷰를 해제하며 `bf_releasebuffer`를 호출하는 순간, Avocet 런타임이 `pinned` 비트를 내리고 `ref_count`를 감소시킵니다.

### 3.2. GPU 텐서 제로 카피 (DLPack 프로토콜)

CPU 또는 CUDA 텐서의 기존 저장소는 DLPack(`DLManagedTensor`)으로 넘길 수 있습니다. 포인터와 해제 콜백을 인계하는 방식으로 저장 장치와 장치 번호를 유지합니다. 리스트를 내보낼 때는 CPU 버퍼를 사용하고, CUDA 저장은 `Tensor.to_cuda`에서 명시합니다. [텐서 API](../../stdlib/std/tensor.md)

### 3.3. 동시성과 GIL / Free-Threaded Python 대응

- **GIL 자동 스코프**: `use py` 모듈 호출은 컴파일러가 `py.with_gil` 경계를 자동 삽입합니다.
- **Free-Threaded Python(3.13+ No-GIL) 최적화**: 링크된 Python 런타임이 Free-Threaded 빌드인 경우, 컴파일러/런타임이 GIL 잠금을 생략하고 Avocet 객체 헤더의 `kind` 비트만 원자적(`01`)으로 승격시켜 멀티스레드 병렬 호출을 허용합니다.
- **스레드 격리**: `py.Object` 핸들은 `task.scope`의 `spawn` 경계를 직접 넘길 수 없으며, 순수 Avocet 값 타입으로 변환하거나 명시적 `py.Shared<T>`를 거쳐야 합니다.

### 3.4. Python NumPy·PyTorch 제로 카피 호출 예시

```avocet
use py "numpy" as np
use py "torch" as torch

pub fn normalize_with_python(data: [f32]) -> Result<[f32], PyError>
    requires data.len > 0
{
    // 1. Buffer Protocol을 통해 복사 없이 NumPy 배열 뷰 생성 (data 자동 Pinning)
    let arr = py.as_buffer(data)?

    // 2. Python C-API 직접 호출 (Python 예외 발생 시 '?'로 PyError 전파)
    let mean: f32 = np.mean(arr)?
    let std: f32  = np.std(arr)?

    // 3. 계산 집약적 루프는 다시 Avocet 네이티브 SIMD/GPU로 고속 처리
    if std == 0.0 {
        return Ok(data)
    }
    return Ok(std.par.map(data, |x| (x - mean) / std))
}

pub fn run_torch_layer(gpu_buf: std.tensor.Tensor<f32>) -> Result<std.tensor.Tensor<f32>, PyError> {
    // GPU 메모리 복사 없이 DLPack 포인터만 PyTorch로 전달
    let capsule = gpu_buf.to_dlpack()?
    let py_tensor = torch.from_dlpack(capsule)?
    let out_py    = torch.nn.functional.gelu(py_tensor)?

    // PyTorch 결과 텐서를 다시 DLPack으로 Avocet GPU 버퍼로 제로 카피 회수
    return std.tensor.from_dlpack<f32>(out_py)
}
```

---

## 4. 바이브 코딩(AI-Native) FFI 통합

- **외부 헤더 실시간 조회 (`avocet_query_symbol`)**: 에이전트가 `avocet_query_symbol("c:sqlite3.h:sqlite3_open")` 또는 `avocet_query_symbol("py:numpy:mean")`을 호출하면, MCP 서버가 로컬 헤더와 `.pyi` 스텁을 파싱해 Avocet 타입으로 변환된 정확한 시그니처를 반환합니다.
- **FFI 전용 AI-JSON 진단 코드**:
  - `E6010 (view_escape)`: `ffi.View<T>`를 함수 밖으로 반환하려 할 때 `.to_owned()` 패치를 `safe_auto_apply: true`로 제안합니다.
  - `E6022 (null_ptr_unchecked)`: C 반환 포인터(`Ptr<T>?`)를 검증 없이 역참조할 때 `?? return Err(...)` 가드 패치를 자동 생성합니다.
  - `W6030 (missing_ffi_defer)`: C 리소스 생성 함수(`*_open`, `*_create`, `malloc`) 호출 후 대응하는 해제 함수가 `defer`로 등록되지 않으면 정적 경고를 출력합니다.
