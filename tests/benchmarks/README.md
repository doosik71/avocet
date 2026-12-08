# 성능 및 AI 자가 치유 벤치마크 (`tests/benchmarks`)

Avocet의 핵심 성능 KPI와 바이브 코딩 효율을 정량적으로 추적하는 벤치마크 스위트입니다.

## 핵심 검증 지표 (KPI)

| 영역 | 목표 지표 | 검증 시점 |
| :--- | :--- | :--- |
| **라이브러리 증분 빌드** | 1만 줄 기준 100 ms 미만 | 단일 함수 수정 시 Release **8.22 ms**, Debug **23.01 ms**. [측정 보고서](incremental_10k.md) |
| **MCP 가상 버퍼 검사 (`avocet_check`)** | `salsa` 캐시 기반 응답 시간 **10ms 미만** | Week 4 / Phase 3 (`avocet_query_symbol` **0.01ms**, `avocet_slice_context` **0.04ms**, 10k 수정 후 **0.63ms**; 30과제 평균 **0.09ms**) |
| **단위 테스트 JIT 실행 (`avocet test`)** | `bank_ok.avo` 네이티브 JIT **50ms 이내** | Week 3 (**0.84ms** Release) |
| **Release CPU 실행 속도 (Cranelift AOT)** | C `-O3` 대비 90~100% | 네 워크로드 중 세 개가 목표 미달. [측정 보고서](phase2_cpu_report.md) |
| **자동 SIMD 벡터화** | 수치 연산 루프에서 수동 SIMD 코드와 동등 처리량 | Week 37 (`[simd_report.md](simd_report.md)`: `scale_add` **91.9%** / `11.52 GB/s`, `dot_reduce` **91.3%** / `38.44 GB/s` vs 수동 C AVX2+FMA `<immintrin.h>`, AVX-512/AVX2/NEON/RVV MLIR 자동 벡터화) |
| **결정적 자동 패치·가드레일** | 2회 이내의 하네스 검증 | 고정 입력 **29/30 (96.7%)**, LLM 호출 0회. [측정 보고서](ai_self_healing_v1_report.md) |
| **아레나 캐시 지역성 (`std.arena`)** | 연속 슬롯 순회가 개별 힙 할당보다 빠름 | Week 49 (`[arena_locality_report.md](arena_locality_report.md)`: 삽입 순서 연결 **2.6배**, 전체 순회 **4.0배** vs `Box` 연결, 200만 노드; 무작위 연결은 동등) |
