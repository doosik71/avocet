# `avocet-ffi`

별도 래퍼 없이 C 헤더(`use c`)와 Python 모듈(`use py`)을 직접 호출하기 위한 제로 코스트 FFI 바인더 크레이트입니다.

> **상태 (Week 42)**: 루트 워크스페이스 멤버입니다. C 헤더 투영(함수 원형, `typedef`, `#define` 상수, `c_layout` 구조체), RFC-0004 Pinning 진단(E6010/E6022/W6030), Cranelift JIT·AOT의 래퍼 없는 C 호출, MCP `c:` 심볼 조회가 동작합니다. Python 바인딩은 Week 43에 구현합니다.

## 주요 역할

- **C FFI (`use c`)**: 경량 `libclang` 파서를 통한 `.h` 헤더 직접 파싱, `c_layout` 구조체 매핑, `T*` → `ffi.Ptr<T>?` 자동 변환
- **Python FFI (`use py`)**: `.pyi` 스텁 파싱, CPython C-API(`PyObject_Vectorcall`) 직접 바인딩, PEP 3118 Buffer Protocol(`py.as_buffer`) 및 DLPack GPU 텐서 제로 카피 연동, GIL/Free-Threaded Python(3.13+) 대응
- **메모리 Pinning 4대 규칙 및 정적 진단**: `E6010 (view_escape)`, `E6022 (null_ptr_unchecked)`, `W6030 (missing_ffi_defer)` 검출
- MCP `avocet_query_symbol`을 통한 외부 C/Python 심볼 실시간 조회 지원

## 현재 구현 (Week 41–42)

- `lib.rs`: 표준 타입 이름(`ffi.Ptr`, `ffi.View`, `ffi.PinGuard`, `ffi.CStr`)과 외부 모듈 경로(`c:<header>`, `py:<module>`) 헬퍼
- `cheader.rs`: libclang 없이 동작하는 C 헤더 투영기
  - 함수 원형, `typedef` 체인, 정수 `#define`·열거자 상수, `c_layout` 구조체의 필드 오프셋·크기·정렬을 읽습니다.
  - `CTarget`(LP64·LLP64·ILP32)에 따라 `long`·`size_t` 크기를 정합니다.
  - 헤더 탐색 순서: 소스 파일 디렉터리 → `-I` 디렉터리 → `AVOCET_C_INCLUDE_PATH`
  - `default_link_library`: 헤더 이름에서 링크할 라이브러리를 정합니다(`sqlite3.h` → `sqlite3`, C 런타임 헤더는 없음).
- `query.rs`: MCP `avocet_query_symbol("c:sqlite3.h:sqlite3_open")` 응답(C 원형, 투영된 Avocet 시그니처, null 가능 여부, 짝 해제 함수, 사용 예)
- `resource.rs`: C 리소스 생성/해제 함수 분류(`*_open`/`*_close`, `malloc`/`free` 등). `W6030` 검사에 사용
- 타입 투영(`avocet-hir` `lower/ffi.rs`)
  - `T*` 반환 → `ffi.Ptr<T>?`, `void*` 인자 → `ffi.Ptr<u8>`
  - `int`·`int64_t`·`size_t`·`double` → `i32`·`i64`·`u64`·`f64`
  - `alias.MACRO` → 정수 리터럴, `p.field` → `c_layout` 필드 읽기
- 코드 생성(`avocet-codegen-cranelift` `jit_ffi.rs`)
  - 플랫폼 C ABI로 직접 호출합니다. `ffi.Ptr<T>?`는 원시 포인터로 표현됩니다(`0` = `none`).
  - `as_c_str()`는 복사 없이 동작하며, 호출 동안 원본 문자열을 Pinning합니다.
  - JIT는 `libloading`으로 라이브러리를 로드하고, AOT는 `-l`/`-L`로 링크합니다.
- 알려진 제약
  - 가변 인자 C 함수, 구조체 값 전달, Avocet 리스트를 C 포인터로 넘기는 기능은 아직 코드 생성에서 지원하지 않습니다.
  - 조건부 컴파일(`#ifdef`)은 평가하지 않습니다.
  - libclang 백엔드는 미구현입니다. 이 환경에 libclang이 없어 검증할 수 없기 때문입니다.

## 관련 문서

- [RFC-0004: 제로 코스트 C/Python FFI 및 메모리 Pinning 규칙](../../docs/rfcs/0004-zero-cost-ffi.md)
