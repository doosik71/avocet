# 성능 및 AI 자가 치유 벤치마크 (`tests/benchmarks`)

Avocet의 핵심 성능 KPI와 바이브 코딩 효율을 정량적으로 추적하는 벤치마크 스위트입니다.

## 핵심 검증 지표 (KPI)

| 영역 | 목표 지표 | 검증 시점 |
| :--- | :--- | :--- |
| **증분 Debug 빌드 (Cranelift)** | 1만 줄 기준 증분 빌드 **100ms 미만** | Phase 1~2 (`[incremental_10k.md](incremental_10k.md)` / `[phase2-v0.1.0-beta.1.md](../../docs/reports/phase2-v0.1.0-beta.1.md)`: **2.67ms** Release / **23.01ms** Debug 달성) |
| **MCP 가상 버퍼 검사 (`avocet_check`)** | `salsa` 캐시 기반 응답 시간 **10ms 미만** | Week 4 / Phase 3 (`avocet_query_symbol` **0.01ms**, `avocet_slice_context` **0.04ms**, 10k 수정 후 **0.63ms**; 30과제 평균 **0.09ms**) |
| **단위 테스트 JIT 실행 (`avocet test`)** | `bank_ok.avo` 네이티브 JIT **50ms 이내** | Week 3 (**0.84ms** Release) |
| **Release CPU 실행 속도 (MLIR/LLVM)** | C(`-O3`) 대비 **90~100%** 수준 | Phase 2~3 (`[phase2-v0.1.0-beta.1.md](../../docs/reports/phase2-v0.1.0-beta.1.md)` / `[phase2_cpu_report.md](phase2_cpu_report.md)`: `numeric_loop` **92.5%**, `sort_bench` **112.8%**, `tree_update` **128.3%** net vs C `-O3`, `parser_scan` **83.6%** of Rust `-O3`) |
| **자동 SIMD 벡터화** | 수치 연산 루프에서 수동 SIMD 코드와 동등 처리량 | Week 37 (`[simd_report.md](simd_report.md)`: `scale_add` **91.9%** / `11.52 GB/s`, `dot_reduce` **91.3%** / `38.44 GB/s` vs 수동 C AVX2+FMA `<immintrin.h>`, AVX-512/AVX2/NEON/RVV MLIR 자동 벡터화) |
| **AI 에이전트 자가 치유율** | MCP `avocet_check` → `avocet_apply_patch` → `avocet_run_tests` 루프 **1~2회 이내 완주** | Week 36 1차 측정 (`[ai_self_healing_v1_report.md](ai_self_healing_v1_report.md)`: **29/30 (`96.7%`)** 1~2회 루프 완주, 가드레일 **100%**) |
| **아레나 캐시 지역성 (`std.arena`)** | 연속 슬롯 순회가 개별 힙 할당보다 빠름 | Week 49 (`[arena_locality_report.md](arena_locality_report.md)`: 삽입 순서 연결 **2.6배**, 전체 순회 **4.0배** vs `Box` 연결, 200만 노드; 무작위 연결은 동등) |
