# `avocet-ffi`

별도 래퍼 없이 C 헤더(`use c`)와 Python 모듈(`use py`)을 직접 호출하기 위한 제로 코스트 FFI 바인더 크레이트입니다.

> **주의**: Phase 3부터 본격 활성화되며 초기 빌드에서는 루트 워크스페이스 `exclude`로 분리합니다.

## 주요 역할

- **C FFI (`use c`)**: 경량 `libclang` 파서를 통한 `.h` 헤더 직접 파싱, `c_layout` 구조체 매핑, `T*` → `ffi.Ptr<T>?` 자동 변환
- **Python FFI (`use py`)**: `.pyi` 스텁 파싱, CPython C-API(`PyObject_Vectorcall`) 직접 바인딩, PEP 3118 Buffer Protocol(`py.as_buffer`) 및 DLPack GPU 텐서 제로 카피 연동, GIL/Free-Threaded Python(3.13+) 대응
- **메모리 Pinning 4대 규칙 및 정적 진단**: `E6010 (view_escape)`, `E6022 (null_ptr_unchecked)`, `W6030 (missing_ffi_defer)` 검출
- MCP `avocet_query_symbol`을 통한 외부 C/Python 심볼 실시간 조회 지원

## 관련 문서

- [RFC-0004: 제로 코스트 C/Python FFI 및 메모리 Pinning 규칙](../../docs/rfcs/0004-zero-cost-ffi.md)
