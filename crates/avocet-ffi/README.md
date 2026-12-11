# `avocet-ffi`

별도 래퍼 없이 C 헤더(`use c`)와 Python 모듈(`use py`)을 직접 호출하기 위한 제로 코스트 FFI 바인더 크레이트입니다.

> **상태 (Week 43)**: 루트 워크스페이스 멤버입니다. C 헤더 투영(함수 원형, `typedef`, `#define` 상수, `c_layout` 구조체), RFC-0004 Pinning 진단(E6010/E6022/W6030), Cranelift JIT·AOT의 래퍼 없는 C 호출, MCP `c:` 심볼 조회가 동작합니다. Python 호출(`use py`, `.pyi` 스텁 타입 검사, PEP 3118 버퍼 공유)과 MCP `py:` 심볼 조회도 동작합니다.

## 주요 역할

- **C FFI (`use c`)**: 경량 `libclang` 파서를 통한 `.h` 헤더 직접 파싱, `c_layout` 구조체 매핑, `T*` → `ffi.Ptr<T>?` 자동 변환
- **Python FFI (`use py`)**: `.pyi` 스텁 파싱, CPython C-API(`PyObject_Vectorcall`) 직접 바인딩, PEP 3118 Buffer Protocol(`py.as_buffer`) 및 DLPack GPU 텐서 제로 카피 연동, GIL/Free-Threaded Python(3.13+) 대응
- **메모리 Pinning 4대 규칙 및 정적 진단**: `E6010 (view_escape)`, `E6022 (null_ptr_unchecked)`, `W6030 (missing_ffi_defer)` 검출
- MCP `avocet_query_symbol`을 통한 외부 C/Python 심볼 실시간 조회 지원

## 현재 구현 (Week 41–43)

- `lib.rs`: 표준 타입 이름(`ffi.Ptr`, `ffi.View`, `ffi.PinGuard`, `ffi.CStr`)과 외부 모듈 경로(`c:<header>`, `py:<module>`) 헬퍼
- `cheader.rs`: libclang 없이 동작하는 C 헤더 투영기
  - 함수 원형, `typedef` 체인, 정수 `#define`·열거자 상수, `c_layout` 구조체의 필드 오프셋·크기·정렬을 읽습니다.
  - `CTarget`(LP64·LLP64·ILP32)에 따라 `long`·`size_t` 크기를 정합니다.
  - 헤더 탐색 순서: 소스 파일 디렉터리 → `-I` 디렉터리 → `AVOCET_C_INCLUDE_PATH`
  - `load_c_header`: 따옴표로 묶인 include는 현재 헤더의 디렉터리를 먼저 탐색합니다. 그다음 두 include 형식 모두 지정한 `-I` 경로와 `AVOCET_C_INCLUDE_PATH`를 탐색합니다. 파일별로 한 번만 읽고 최대 32단계를 따라갑니다. 찾지 못한 include는 건너뛰고 매크로 include와 조건부 전처리는 처리하지 않습니다.
  - `default_link_library`: 헤더 이름에서 링크할 라이브러리를 정합니다(`sqlite3.h` → `sqlite3`, C 런타임 헤더는 없음).
- `pystub.rs`: Python `.pyi` 스텁 투영기
  - 최상위 `def`(`@overload`, PEP 695 제네릭, `/`·`*` 표시, `*args`·`**kwargs`, 기본값), 주석이 붙은 상수, 클래스를 읽습니다. `if sys.version_info` 블록 안의 정의도 포함합니다.
  - 재노출(`from numpy._core.fromnumeric import mean as mean`)과 `*` 임포트를 필요할 때 다른 스텁 파일까지 따라가며, 하위 모듈(`np.linalg.norm`)도 찾습니다.
  - 스텁 탐색 순서: 소스 파일 디렉터리 → `-I` 디렉터리 → `AVOCET_PY_STUB_PATH` → 호스트 인터프리터(`AVOCET_PYTHON`, 없으면 `python3`/`python`)의 `sys.path`
  - 주석 투영: `float` → `f64`, `int` → `i64`, `bool`, `str`, `None` → `()`, `list[float]` → `[f64]`, NumPy 스칼라 별칭(`np.float64` 등). 그 밖에는 `py.Object`
- `query.rs`: MCP `avocet_query_symbol("c:sqlite3.h:sqlite3_open")` 응답(C 원형, 투영된 Avocet 시그니처, null 가능 여부, 짝 해제 함수, 사용 예). `py:numpy:mean` 조회는 스텁 오버로드와 Avocet 호출 시그니처를 반환합니다.
- `resource.rs`: C 리소스 생성/해제 함수 분류(`*_open`/`*_close`, `malloc`/`free` 등). `W6030` 검사에 사용
- 타입 투영(`avocet-hir` `lower/ffi.rs`)
  - `T*` 반환 → `ffi.Ptr<T>?`, `void*` 인자 → `ffi.Ptr<u8>`
  - `int`·`int64_t`·`size_t`·`double` → `i32`·`i64`·`u64`·`f64`
  - `alias.MACRO` → 정수 리터럴, `p.field` → `c_layout` 필드 읽기
- 코드 생성(`avocet-codegen-cranelift` `jit_ffi.rs`)
  - 플랫폼 C ABI로 직접 호출합니다. `ffi.Ptr<T>?`는 원시 포인터로 표현됩니다(`0` = `none`).
  - `as_c_str()`는 복사 없이 동작하며, 호출 동안 원본 문자열을 Pinning합니다.
  - JIT는 `libloading`으로 라이브러리를 로드하고, AOT는 `-l`/`-L`로 링크합니다.
- Python 호출(`avocet-hir` `lower/py.rs`, `avocet-codegen-cranelift` `jit_py.rs`, `avocet-rt` `python.rs`)
  - 모든 호출은 `Result<T, PyError>`를 반환합니다. 스텁이 하나의 반환 타입을 주지 않으면 문맥이 `T`를 정합니다(`let mean: f32 = np.mean(arr)?`).
  - 런타임은 CPython을 실행 시 로드하며(링크하지 않음) 모든 호출에서 GIL을 잡습니다. Python 예외는 `PyError`로 바뀝니다.
  - `py.as_buffer(xs)`는 리스트 메모리를 복사 없이 노출하는 PEP 3118 `memoryview`를 반환합니다. Python 뷰가 열려 있는 동안 리스트는 Pinning됩니다.
- 알려진 제약
  - 가변 인자 C 함수, 구조체 값 전달, Avocet 리스트를 C 포인터로 넘기는 기능은 아직 코드 생성에서 지원하지 않습니다.
  - 조건부 컴파일(`#ifdef`)은 평가하지 않습니다.
  - libclang 백엔드는 미구현입니다. 이 환경에 libclang이 없어 검증할 수 없기 때문입니다.
  - Python 호출은 위치 인자만 지원하며, `py.Object`의 메서드 호출과 Perceus 기반 `py.Object` 해제는 아직 지원하지 않습니다.

## 관련 문서

- [RFC-0004: 제로 코스트 C/Python FFI 및 메모리 Pinning 규칙](../../docs/rfcs/0004-zero-cost-ffi.md)
