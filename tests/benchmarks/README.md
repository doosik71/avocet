# 성능 및 AI 자가 치유 벤치마크 (`tests/benchmarks`)

Avocet의 핵심 성능 KPI와 바이브 코딩 효율을 정량적으로 추적하는 벤치마크 스위트입니다.

## JSON 파싱 처리량 (Week 63)

`avocet run --release tests/benchmarks/cpu/json_decode.avo`는 73바이트 JSON 객체를 10만 번 역직렬화하고 결과의 체크섬을 검증한다. Windows x64에서 Cranelift로 실행했을 때 7,300,000바이트를 약 350ms에 처리했다(약 20 MiB/s). 출력의 바이트 수와 소요 시간으로 처리량을 다시 계산할 수 있다.

## 텐서 행렬곱 (Week 66)

[`tensor/matmul.avo`](tensor/matmul.avo)는 384×384 `f32` 텐서를 준비하고 첫 행렬곱의 값과 크기를 검증한다. 준비 실행 뒤 행렬곱을 다섯 번 수행한다. `AVOCET_BACKEND=cpu`와 `AVOCET_BACKEND=cuda`에서 같은 Release 실행 파일을 실행한다. CUDA 측정에는 호스트 텐서의 입력 업로드와 결과 읽기 시간이 포함된다.

Windows x64와 NVIDIA GeForce RTX 5080에서 CPU AVX는 19 ms, CUDA는 6 ms였다. CUDA 측정에서 HAL 추적은 다섯 번 모두 GPU에서 실행됐음을 확인했다. 호스트 코드는 Cranelift 대체 경로로 링크했고 런타임은 Rust Release 프로필로 빌드했다.

## 실제 LLM 자가 치유 (Week 68)

[100개 과제 하네스와 재생 방법](self_healing/README.md) · [측정 보고서](ai_self_healing_week68_report.md)

## 핵심 검증 지표 (KPI)

| 영역 | 목표 지표 | 검증 시점 |
| :--- | :--- | :--- |
| **라이브러리 증분 빌드** | 1만 줄 기준 100 ms 미만 | 단일 함수 수정 시 Release **8.22 ms**, Debug **23.01 ms**. [측정 보고서](incremental_10k.md) |
| **MCP 가상 버퍼 검사 (`avocet_check`)** | `salsa` 캐시 기반 응답 시간 **10ms 미만** | Week 4 / Phase 3 (`avocet_query_symbol` **0.01ms**, `avocet_slice_context` **0.04ms**, 10k 수정 후 **0.63ms**; 30과제 평균 **0.09ms**) |
| **단위 테스트 JIT 실행 (`avocet test`)** | `bank_ok.avo` 네이티브 JIT **50ms 이내** | Week 3 (**0.84ms** Release) |
| **Release CPU 실행 속도** | C `-O3` 대비 90~100% | 네 워크로드 중 세 개가 목표 미달. [Week 58 통합 성능 보고서](../../docs/reports/week58-performance.md#cpu) |
| **SIMD 실행 속도** | 수치 연산 루프에서 수동 SIMD 코드와 동등 처리량 | 런타임 SIMD 실행과 MLIR 벡터 IR을 각각 검증했다. [Week 58 통합 성능 보고서](../../docs/reports/week58-performance.md#simd) |
| **결정적 자동 패치·가드레일** | 2회 이내의 하네스 검증 | 고정 입력 **29/30 (96.7%)**, LLM 호출 0회. [측정 보고서](ai_self_healing_v1_report.md) |
| **아레나 캐시 지역성 (`std.arena`)** | 연속 슬롯 순회가 개별 힙 할당보다 빠름 | Week 49 (`[arena_locality_report.md](arena_locality_report.md)`: 삽입 순서 연결 **2.6배**, 전체 순회 **4.0배** vs `Box` 연결, 200만 노드; 무작위 연결은 동등) |
