# Week 70 보안·메모리·퍼징 감사

감사는 Linux x86_64에서 입력 파싱, MIR 계약·별칭 검사, FFI 타입 투영, HAL 커널 메타데이터, 네이티브 런타임의 메모리와 동시성 검사를 실행했다.

| 항목 | 구현과 검증 |
| :--- | :--- |
| CI-1 | SQLite 헤더, NumPy, CPU PyTorch를 갖춘 FFI 잡과 lavapipe Vulkan 잡을 추가했다. 릴리스 게이트는 PostgreSQL, 교차 GCC·QEMU, Wasmtime도 준비한다. FFI·Vulkan E2E 실행은 누락된 의존성으로 건너뛴 검사 수를 기록하고 하나라도 있으면 실패한다. |
| CI-2 | ARM64와 RISC-V에 교차 GCC가 있으면 링크 성공을 요구한다. 교차 CI와 릴리스 게이트에서는 QEMU 실행도 필수다. 로컬에서는 ARM64·RISC-V 실행 출력과 x86_64·WASM 출력을 대조했다. |
| CI-4, CI-5 | Python 프로토타입 대조를 12개 사례로 확대했다. E1010–E1013은 메시지, span 위치, 수정 범위와 치환 텍스트까지 비교한다. UI 게이트는 입력 회귀 테스트와 저장된 진단 스냅샷 대조를 요구한다. |
| CI-7 | Linux JIT 페이지를 익명 매핑으로 배치했다. ASAN에서 Cranelift JIT UI 테스트 5개를 통과시켰다. AOT 테스트 3개는 별도 C 링크 드라이버로 ASAN 런타임을 연결한다. sanitizer 실행에서도 JIT의 실행·출력 검증을 유지하고, 50ms 시간 기준은 일반 빌드에서 판정한다. |
| FFI-3 | `py.as_buffer`는 읽기 전용 제로 카피 뷰를 유지한다. `py.as_writable_buffer`는 Python이 독립적으로 수정할 수 있는 스냅샷을 만든다. CPython 3.13t에서 GIL이 꺼져 있음을 확인하고 런타임·CLI 회귀 테스트를 실행했다. |

퍼징은 기존 파서 10만 사례에 더해 MIR 계약·가변 인자, C 헤더·Python 스텁 투영, HAL 커널 범위를 각각 생성해 검증한다. C 헤더의 미완성 본문과 Python 스텁의 빈 매개변수에서 발견한 파서 패닉을 수정했다. Python FFI는 선택한 인터프리터의 모듈 검색 순서를 사용하며, 공유 리스트의 pin 상태와 Python 버퍼 보유 수를 동기화한다. 이번 검사 범위에서 미해결 Critical·High 결함은 확인되지 않았다.

필수 의존성을 켠 로컬 전체 테스트는 386개가 통과했다. 릴리스 프로필 FFI 14개와 Vulkan 6개가 통과했고, 두 E2E 잡에서 누락된 의존성은 0건이었다. Rust TSAN 테스트 21개와 컴파일된 Avocet 동시성 프로브를 통과했다. 네이티브 프로브는 Rust nightly에 포함된 LLVM TSAN 런타임으로 링크한다.

로컬 Vulkan 검증에는 lavapipe를 사용했다. CUDA 하드웨어 실행과 GitHub에 호스팅된 릴리스 워크플로의 실행 결과는 이 보고서의 로컬 결과에 포함하지 않는다. CPython 자체의 프로세스 종료 시 할당에는 기존 LSAN 억제를 적용했다.
