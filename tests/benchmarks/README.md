# 성능 및 AI 자가 치유 벤치마크 (`tests/benchmarks`)

Avocet의 핵심 성능 KPI와 바이브 코딩 효율을 정량적으로 추적하는 벤치마크 스위트입니다.

## 핵심 검증 지표 (KPI)

| 영역 | 목표 지표 | 검증 시점 |
| :--- | :--- | :--- |
| **증분 Debug 빌드 (Cranelift)** | 1만 줄 기준 증분 빌드 **100ms 미만** | Phase 1~2 (`[incremental_10k.md](incremental_10k.md)`: **8.22ms** Release / **23.01ms** Debug 달성) |
| **MCP 가상 버퍼 검사 (`avocet_check`)** | `salsa` 캐시 기반 응답 시간 **10ms 미만** | Week 4 / Phase 3 |
| **단위 테스트 JIT 실행 (`avocet test`)** | `bank_ok.avo` 네이티브 JIT **50ms 이내** | Week 3 |
| **Release CPU 실행 속도 (MLIR/LLVM)** | C(`-O3`) 대비 **90~100%** 수준 | Phase 2~3 (`[phase2_cpu_report.md](phase2_cpu_report.md)`: Cranelift AOT 기준 `numeric_loop` **97.1%**, `sort_bench` **74.8%**, `tree_update` **73.8%**, `parser_scan` **71.4%** net vs C `-O3` 달성; `sort_bench`·`parser_scan`은 `rustc -O3` 대등) |
| **자동 SIMD 벡터화** | 수치 연산 루프에서 수동 SIMD 코드와 동등 처리량 | Phase 3 |
| **AI 에이전트 자가 치유율** | MCP `avocet_check` → `avocet_apply_patch` → `avocet_run_tests` 루프 **1~2회 이내 완주** | Week 4+ |
