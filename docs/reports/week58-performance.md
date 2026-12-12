# Week 58 CPU 및 SIMD 성능 재측정

2026-12-10에 커밋 `63f5fec75f10404905bd1cd0ad3750d58e18af60`의 컴파일러와 벤치마크 소스를 측정했다. 호스트는 Windows x86_64 10.0.26300과 Intel Core Ultra 9 285K였다. Avocet CLI와 런타임은 Cargo Release로 빌드했다. LLVM 백엔드는 LLVM 19.1.0의 `llc -O3`, C 기준은 GCC 13.2.0의 `-O3`, Rust 기준은 rustc 1.99.1의 `-C opt-level=3`를 사용했다.

## CPU

[CPU E2E](../../crates/avocet-cli/tests/cpu_benchmarks_e2e.rs)는 워크로드별 실행 파일을 다섯 번 실행하고 벽시계 시간의 중앙값을 취한다. 순 실행 시간은 빌드 경로별 빈 프로그램의 시작 시간 중앙값을 뺀 값이다. 시작 시간은 LLVM 13.26 ms, Cranelift 13.42 ms, C 12.34 ms, Rust 13.40 ms였다. 상대 성능은 C 순 실행 시간을 Avocet 순 실행 시간으로 나눈 비율이며 합격 기준은 90%다.

| 워크로드 | Avocet 백엔드 | Avocet 원시 ms | C 원시 ms | Avocet 순 ms | C 순 ms | Rust 순 ms | C 대비 | 판정 | 체크섬 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| `numeric_loop` | LLVM | 48.61 | 47.24 | 35.34 | 34.90 | 37.08 | 98.7% | 달성 | 2399999909 |
| `sort_bench` | Cranelift | 104.69 | 49.56 | 91.28 | 37.21 | 32.07 | 40.8% | 미달 | 3218632609 |
| `tree_update` | Cranelift | 118.18 | 92.15 | 104.76 | 79.81 | 80.45 | 76.2% | 미달 | 199999997 |
| `parser_scan` | Cranelift | 58.70 | 25.20 | 45.29 | 12.86 | 19.71 | 28.4% | 미달 | 3752465280 |

Avocet, C, Rust의 체크섬이 네 워크로드 모두 일치했다. LLVM 경로는 실행 가능한 CFG에서 스칼라 `while`과 양의 상수에 대한 정수 나머지를 하강해 `numeric_loop`를 실행했다. 최초 확인 실행의 `numeric_loop`는 83.9%였다. 표에는 CPU와 SIMD를 연속 실행한 최종 측정의 중앙값을 기록했으며, 이 결과만으로 90% 달성이 재현된다고 결론 내리기는 어렵다.

`sort_bench`의 복잡한 `while`은 CFG로 하강한다. MLIR은 모든 진입 경로에서 같은 리스트 길이와 인덱스에 대해 이전 검사가 성공한 경우에만 반복 검사를 지운다. 길이를 보존하는 리스트 CoW는 이 근거를 유지한다. `sort_bench`의 MLIR 분석에서 15개 검사 중 6개를 제거했다. 실행 파일은 `mut [i64]` 매개변수 때문에 Cranelift를 사용하므로 표의 실행 시간은 이 MLIR 변경의 효과를 측정하지 않는다.

`tree_update`는 재귀 레코드가 LLVM 실행 범위를 벗어난다. MIR 회귀 테스트는 `bump_node`의 FBIP 재사용 지점 1개와 유지되는 자식 필드의 참조 계수 쌍 제거를 확인한다. `parser_scan`은 리스트 `push`의 LLVM 실행 하강이 없어 Cranelift를 사용한다. 미달 세 항목과 `numeric_loop`의 재현성은 [REL-2 성능 튜닝](../milestone.md#보완-항목-배치표)에서 다시 검증한다.

## CoW 탐침

[`cow_loop.avo`](../../tests/benchmarks/cpu/cow_loop.avo)는 단독 소유 리스트의 한 원소를 3천만 회 갱신한다. MIR의 반복문 본문에는 `make_unique`가 0개다. LLVM은 원소 접근 검사 3개 중 1개를 제거했다. 각 실행 파일을 한 번 예열한 뒤 순서를 교대하며 11회씩 실행했고, 모든 실행에서 `30000000`이 나왔다. 시작 시간을 포함한 중앙값과 최솟값·최댓값이다.

| Release 백엔드 | 중앙값 ms | 범위 ms |
| --- | ---: | ---: |
| LLVM | 80.55 | 80.31–82.47 |
| Cranelift | 75.28 | 74.77–76.13 |

두 백엔드가 같은 CoW 최적화가 적용된 MIR을 컴파일했으므로 이 비교에는 리스트 접근과 루프 코드 생성 차이가 함께 반영된다. CoW 검사 제거 자체의 전후 측정은 [Week 54 기록](../milestone.md#week-54-검증과-cow-측정)에 있다.

## SIMD

[SIMD E2E](../../crates/avocet-cli/tests/simd_benchmarks_e2e.rs)는 오브젝트 재배치로 `scale_add`의 `avocet_par_scale_add_f64`와 `dot_reduce`의 `avocet_par_dot_f64` 참조를 확인한다. 측정된 실행 파일은 Cranelift로 생성했고, 두 함수는 직접 작성한 Rust 런타임 SIMD 커널이다. 별도의 MLIR 테스트는 AVX-512, AVX2, NEON, RVV 벡터 IR을 검사한다.

C `scale_add`는 `-O3 -mavx2 -ffp-contract=off`로 컴파일해 런타임처럼 곱셈과 덧셈을 각각 반올림했다. C `dot_reduce`는 `-O3 -mavx2 -mfma`로 컴파일했다. 시작 시간은 Avocet 12.87 ms, C 12.49 ms였다. 처리량은 명목 데이터 크기를 순 실행 시간으로 나눈 값이며 초기화와 할당 비용을 포함한다.

| 워크로드 | Avocet 원시 / 순 ms | C 원시 / 순 ms | Avocet / C GB/s | C 대비 | 체크섬 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `scale_add` | 81.39 / 68.53 | 74.43 / 61.94 | 11.67 / 12.92 | 90.4% | 6804 |
| `dot_reduce` | 149.77 / 136.91 | 138.08 / 125.59 | 35.06 / 38.22 | 91.7% | 866 |

두 체크섬은 C와 일치했고, 처리량은 수동 C SIMD 기준보다 낮았다. 이 수치로 MLIR 자동 벡터화의 실행 처리량을 평가할 수 없다.

## 재현

저장소 루트에서 LLVM 19 실행 파일이 있는 환경을 사용한다. 아래 PowerShell 명령은 실행 경로와 체크섬마다 검증한 뒤 시간을 출력한다.

```powershell
$env:AVOCET_LLVM_CLANG = (Get-Command llc).Source
cargo build --offline --release -p avocet-rt
$env:AVOCET_RT_DIR = Join-Path (Resolve-Path target) 'release'
cargo test --offline --release -p avocet-cli --test cpu_benchmarks_e2e --test simd_benchmarks_e2e -- --nocapture --test-threads=1
cargo test --offline -p avocet-codegen-mlir --test linalg_vector_simd_tests --test contract_opt_and_scf_tests
target/release/avocet.exe build --release tests/benchmarks/cpu/sort_bench.avo -o target/week58-sort.exe
```

CoW 백엔드 비교에서는 같은 소스를 LLVM과 명시적으로 폴백시킨 Cranelift로 각각 빌드한다.

```powershell
$source = 'tests/benchmarks/cpu/cow_loop.avo'
target/release/avocet.exe check --dump-mir $source
$bins = @('target/week58-cow-llvm.exe', 'target/week58-cow-cranelift.exe')
target/release/avocet.exe build --release $source -o $bins[0]
$env:AVOCET_LLVM_CLANG = Join-Path (Resolve-Path target) 'missing-week58-llvm'
target/release/avocet.exe build --release $source -o $bins[1]
foreach ($bin in $bins) { & $bin }
for ($sample = 0; $sample -lt 11; $sample++) {
    $first = $sample % 2
    foreach ($index in @($first, (1 - $first))) {
        $watch = [Diagnostics.Stopwatch]::StartNew()
        $checksum = & $bins[$index]
        $watch.Stop()
        if ($LASTEXITCODE -ne 0 -or $checksum -ne '30000000') { throw "Unexpected checksum: $checksum" }
        [pscustomobject]@{ Binary = $bins[$index]; ElapsedMs = $watch.Elapsed.TotalMilliseconds }
    }
}
```
