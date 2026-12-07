# Avocet RFC (Request for Comments) 인덱스

본 디렉터리는 Avocet 언어의 핵심 아키텍처, 메모리 모델, 컴파일러 파이프라인, AI-Native 툴체인, FFI 및 런타임 설계 결정을 기록하는 RFC 저장소입니다.

## RFC 목록

| 번호 | 문서 | 상태 | 핵심 주제 |
| :--- | :--- | :--- | :--- |
| **RFC-0001** | [MVS + Perceus 메모리 관리 아키텍처](0001-memory-mvs-perceus.md) | Frozen (Phase 1 / `v0.1.0-alpha.2`) | 2급 참조, 배타적 가변 접근, Perceus RC/FBIP, 64비트 객체 헤더 |
| **RFC-0002** | [AI-JSON 에러 포맷 및 내장 MCP 서버 인터페이스](0002-ai-json-and-mcp.md) | Frozen (Phase 1 / `v0.1.0-alpha.2`) | `--error-format=ai-json`, `avocet mcp` 도구/리소스, 1~2회 자가 치유 루프 |
| **RFC-0003** | [MIR → MLIR → CPU/WASM/GPU 백엔드 아키텍처](0003-backend-mlir-llvm.md) | Frozen (Phase 1 / `v0.1.0-alpha.2`) | 듀얼 백엔드(Cranelift/MLIR+LLVM), `avocet` 다이얼렉트, 5단계 점진적 하강 |
| **RFC-0004** | [제로 코스트 C/Python FFI 및 메모리 Pinning 규칙](0004-zero-cost-ffi.md) | Frozen (Phase 1 / `v0.1.0-alpha.2`) | 메모리 핀 4대 규칙, C 헤더 직접 임포트, Python C-API/PEP 3118/DLPack |
| **RFC-0005** | [Avocet HAL 이기종 런타임 및 Fat Binary 아키텍처](0005-avocet-hal-runtime.md) | Frozen (Phase 1 / `v0.1.0-alpha.2`) | Fat Binary 섹션, 무의존 로딩, 비용 기반 디스패치, HAL VTable, `HalBuffer` |
