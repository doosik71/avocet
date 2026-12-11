# Avocet 표준 라이브러리 (`stdlib`)

Avocet 언어로 작성되는 공식 표준 라이브러리 디렉터리입니다. 모든 모듈은 `.` 경로 구분자(`use std.fs`)를 따르며 예외 대신 `Result<T, E>`와 `T?`를 반환합니다.

`std.fs`, `std.path`, `std.time`, `std.db`, `std.net`, `std.http`, `std.tensor`의 공개 함수 선언은 각 모듈의 `.avo` 파일에 있습니다. 이 파일의 `extern fn`은 문서 생성과 API 서명 확인을 위한 선언이며 실행 코드를 제공하지 않습니다. 실제 구현은 컴파일러와 런타임의 내장 API에 있습니다. `std.core`와 `std.collections`은 별도 모듈 import 없이 수신자 메서드로 제공되므로 `.avo` 함수 선언 파일 대신 내장 API 카탈로그로 문서화합니다. `avocet doc --stdlib --output target/doc`은 두 종류를 함께 렌더링합니다.

## 핵심 모듈 구성 계획 (`stdlib/std/`)

| 모듈              | 역할                                                                                                                                   | 관련 RFC / 스펙                                          |
| :---------------- | :------------------------------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------- |
| `std.core`        | 내장 문자열·숫자 메서드와 보간 서식 지정자 (`trim`, `split`, `parse_int`, `{x:>8.2}`) — `use` 없이 사용, Week 49 구현                  | [avocet-spec.md](../docs/spec/avocet-spec.md)            |
| `std.collections` | 리스트 메서드 (`map`, `filter`, `sorted`, `sort_by`, `fold`, `join`) — Week 49 구현. 맵 코드 생성은 미지원                             | [avocet-spec.md](../docs/spec/avocet-spec.md)            |
| `std.fs`          | 동기 파일 시스템 I/O (`read_text`, `write_text`, `list_dir`, `remove_dir_all` 등, `Result<T, str>` 반환) — Week 50 구현, 네이티브 타깃 | [avocet-spec.md](../docs/spec/avocet-spec.md)            |
| `std.path`        | 디스크를 읽지 않는 경로 조작 (`join`, `parent`, `extension`, `normalize`), 모든 OS에서 `/` 구분자 — Week 50 구현                       | [avocet-spec.md](../docs/spec/avocet-spec.md)            |
| `std.json`        | `encode`, `decode<T>`, `Serialize`, `Deserialize`를 제공하는 정적 타입 기반 JSON 코덱 (Week 63, 네이티브 타깃)                         | [언어 명세](../docs/spec/avocet-spec.ko.md#json-stdjson) |
| `std.net`         | TCP·TLS 소켓 연결, 수신, 바이트 I/O (Week 64)                                                                                          | [네트워킹](std/network.md)                               |
| `std.http`        | HTTP/1.1·HTTP/2 클라이언트와 서버, `get_text`, `get_json<T>` (Week 64)                                                                 | [네트워킹](std/network.md)                               |
| `std.task`        | 구조적 동시성 (`task.scope`, `s.spawn`, `.timeout`)                                                                                    | [avocet-spec.md](../docs/spec/avocet-spec.md)            |
| `std.time`        | 단조 시계 `Instant`, 부호 있는 나노초 `Duration`, `sleep`, `unix_ms` — Week 50 구현, 네이티브 타깃                                     | [avocet-spec.md](../docs/spec/avocet-spec.md)            |
| `std.db`          | SQLite·PostgreSQL 연결 풀, 트랜잭션, 매개변수 바인딩, 행 삽입 (Week 65)                                                                | [데이터베이스](std/db.md)                                |
| `std.par`         | MLIR 데이터 병렬 연산 (`map`, `zip_map`, `reduce` — CPU SIMD / GPU 오프로드)                                                           | [RFC-0003](../docs/rfcs/0003-backend-mlir-llvm.md)       |
| `std.arena`       | 순환 자료구조용 세대 인덱스 아레나 (`Pool<T>`, `Id<T>`) — Week 49 네이티브 런타임 구현, 참조 의미론은 [`std/arena.avo`](std/arena.avo) | [RFC-0001](../docs/rfcs/0001-memory-mvs-perceus.md)      |
| `std.tensor`      | 다차원 텐서, 브로드캐스팅, 행렬곱, CPU·CUDA 저장소, DLPack 교환 (Week 66)                                                              | [텐서 API](std/tensor.md)                                |
| `ffi` / `py`      | C FFI (`Ptr<T>`, `View<T>`, `PinGuard<T>`) 및 Python FFI (`as_buffer`, `Shared<T>`, `PyError`)                                         | [RFC-0004](../docs/rfcs/0004-zero-cost-ffi.md)           |
