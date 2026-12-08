# UI 스냅샷 테스트 (`tests/ui`)

컴파일 성공 케이스와 AI-JSON 진단 출력(`--error-format=ai-json`)을 `insta` 스냅샷으로 회귀 검증하는 디렉터리입니다.

## 핵심 규칙 (Diagnostic-First)

- 새로운 문법·정적 분석·계약·FFI 규칙을 추가할 때는 구현보다 먼저 기대되는 AI-JSON 스냅샷 테스트를 이곳에 추가합니다.
- 초기 Week 1~3 핵심 기준 케이스:
  - `bank_ok.avo`: `requires`, `old(...)`, `ensures`, `mut` 제자리 갱신, 인라인 `test` 통과
  - `bank_alias.avo`: `transfer(acc, acc, 300)`에서 `E2041` (`primary` + `conflict` 스팬 및 `.clone()` 패치) 출력
  - `bank_contract.avo`: `withdraw(b, -100)`에서 `E3012` (`safe_auto_apply: true` 가드 패치) 출력
  - 문법 오류(`E1xxx`), 불변 변수 수정(`E2042`), 사후 조건 위반(`E3013`) 케이스
- Week 41 FFI Pinning & 안전성 케이스 (RFC-0004, `crates/avocet-mir/tests/ffi_safety_tests.rs`):
  - `include/`: 테스트 전용 C 헤더(`sqlite3.h`, `avocet_demo_libc.h`). `use c "..."` 해석 시 이 경로를 include 디렉터리로 사용합니다 (CLI에서는 `AVOCET_C_INCLUDE_PATH`).
  - `pass/ffi_sqlite_pinning.avo`: 진단 0건 + `ffi_pin`/`ffi_unpin`이 외부 호출을 감싸고 `drop`이 unpin 이후에 오는지 CFG 덤프(`mir_cfg_ffi_sqlite_pinning`)로 검증
  - `fail_ffi/err_ffi_view_escape.avo`: `E6010` ×5 (`.to_owned()` 패치)
  - `fail_ffi/err_ffi_null_unchecked.avo`: `E6022` ×4 (`?? return ...` 가드 패치, 반환 타입별 안전성 판정)
  - `fail_ffi/warn_ffi_missing_defer.avo`: `W6030` ×3 (`defer ffi { ...release(h) }` / `defer guard.release()` 패치)
- Week 42 래퍼 없는 C 호출 케이스 (`crates/avocet-codegen-cranelift/tests/ffi_c_tests.rs`):
  - `pass/jit_ffi_libc.avo`: C 런타임 함수(`strlen`, `abs`, `getenv`, `localeconv`, `malloc`/`free`), 헤더 상수, `c_layout` 필드 읽기를 Cranelift JIT로 실행 (모든 OS에서 추가 라이브러리 없이 동작)
  - `docs/examples/ffi/sqlite_query.avo`: 시스템 SQLite가 있으면 JIT와 AOT 네이티브 바이너리 모두로 실행합니다. Windows SDK의 `winsqlite3`를 사용하며, 다른 OS에서는 `AVOCET_TEST_SQLITE_INCLUDE`/`AVOCET_TEST_SQLITE_LIB`로 지정합니다.
- Week 43 Python 호출 케이스 (`crates/avocet-codegen-cranelift/tests/ffi_py_tests.rs`, Python 런타임이 없으면 건너뜀):
  - `pass/jit_ffi_python.avo`: `include/math.pyi` 스텁으로 타입을 검사한 `math` 호출, 스텁 없는 `statistics` 동적 호출, Python 예외 → `PyError`, 모듈 속성(`math.pi?`), `py.Object` 변환, `py.as_buffer` 버퍼 공유
  - `docs/examples/ffi/numpy_normalize.avo`: NumPy 자체 스텁으로 타입 검사, JIT와 AOT 네이티브 바이너리로 실행, `ndarray.ctypes.data`가 Avocet 리스트 메모리 주소와 같은지 확인
