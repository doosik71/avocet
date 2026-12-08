# `avocet-ffi`

별도 래퍼 없이 C 헤더(`use c`)와 Python 모듈(`use py`)을 직접 호출하기 위한 제로 코스트 FFI 바인더 크레이트입니다.

> **상태 (Week 41)**: 루트 워크스페이스 멤버로 활성화되었습니다. C 헤더 스캐너·리소스 분류기·RFC-0004 Pinning 진단(E6010/E6022/W6030)이 동작하며, Python 바인딩·`c_layout` 구조체 매핑은 후속 주차에서 구현합니다.

## 주요 역할

- **C FFI (`use c`)**: 경량 `libclang` 파서를 통한 `.h` 헤더 직접 파싱, `c_layout` 구조체 매핑, `T*` → `ffi.Ptr<T>?` 자동 변환
- **Python FFI (`use py`)**: `.pyi` 스텁 파싱, CPython C-API(`PyObject_Vectorcall`) 직접 바인딩, PEP 3118 Buffer Protocol(`py.as_buffer`) 및 DLPack GPU 텐서 제로 카피 연동, GIL/Free-Threaded Python(3.13+) 대응
- **메모리 Pinning 4대 규칙 및 정적 진단**: `E6010 (view_escape)`, `E6022 (null_ptr_unchecked)`, `W6030 (missing_ffi_defer)` 검출
- MCP `avocet_query_symbol`을 통한 외부 C/Python 심볼 실시간 조회 지원

## 현재 구현 (Week 41)

- `lib.rs`: 표준 타입 이름(`ffi.Ptr`, `ffi.View`, `ffi.PinGuard`, `ffi.CStr`)과 외부 모듈 경로(`c:<header>`, `py:<module>`) 헬퍼
- `cheader.rs`: libclang 없이 동작하는 C 함수 원형 스캐너(`parse_c_header`, `resolve_header`). 탐색 순서는 소스 파일 디렉터리 → 전달된 include 디렉터리 → `AVOCET_C_INCLUDE_PATH`
- `resource.rs`: C 리소스 생성/해제 함수 분류(`*_open`/`*_close`, `malloc`/`free` 등). `W6030` 검사에 사용
- 타입 투영(`avocet-hir` `lower/ffi.rs`): `T*` 반환 → `ffi.Ptr<T>?`, `void*` 인자 → `ffi.Ptr<u8>`, `int`/`int64_t`/`size_t`/`double` → `i32`/`i64`/`u64`/`f64`
- 알려진 제약: C `long` 크기를 호스트 OS 기준으로 정함 (Week 42에서 타깃 트리플 기준으로 변경 예정)

## 관련 문서

- [RFC-0004: 제로 코스트 C/Python FFI 및 메모리 Pinning 규칙](../../docs/rfcs/0004-zero-cost-ffi.md)
