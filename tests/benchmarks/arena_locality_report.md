# `std.arena` 캐시 지역성 벤치마크 (Week 49)

`std.arena.Pool<T>`에 노드를 두고 `Id<T>`로 연결한 구조와, 노드마다 힙에 따로 할당해 포인터로 연결한 구조의 순회 비용을 비교합니다.

- 측정 환경: Intel Core i7-9700KF (3.6 GHz, L3 12 MB), 48 GB RAM, Windows 11, `cargo test --release`
- 측정 값: 5회 실행의 중앙값, 노드 하나당 나노초(ns/node)

## 런타임 비교 (`runtime/avocet-rt/tests/rt_arena_locality_bench.rs`)

같은 연결 리스트를 다섯 가지 방식으로 순회합니다.

| 방식 | 구성 |
| :--- | :--- |
| `arena_sweep` | 아레나의 모든 슬롯을 앞에서부터 순회 (`Pool::iter`) |
| `arena_in_order` | 아레나에 삽입한 순서대로 `Id`를 따라감 |
| `arena_linked` | 아레나 노드를 무작위 순서로 연결하고 `Id`를 따라감 |
| `box_in_order` | 노드마다 `Box`를 연결 순서대로 할당하고 포인터를 따라감 (할당기에 가장 유리한 경우) |
| `box_scattered` | `Box`를 무작위 순서로, 다른 크기의 할당과 섞어서 할당한 뒤 포인터를 따라감 |

| 노드 수 | `arena_sweep` | `arena_in_order` | `box_in_order` | `arena_linked` | `box_scattered` |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 65,536 (L3에 들어감) | 0.67 | 1.98 | 3.03 | 11.54 | 11.03 |
| 2,097,152 (L3를 넘음) | 1.85 | 2.81 | 7.41 | 80.74 | 88.38 |

- 삽입 순서로 연결을 따라가면 아레나가 `Box`보다 1.5배(L3 안), 2.6배(L3 밖) 빠릅니다. 슬롯이 연속된 배열에 있어 하드웨어 프리페처가 다음 노드를 미리 읽습니다.
- 그래프 전체를 한 번씩 훑는 작업(마킹, 레이아웃, 거리 초기화)은 연결을 따라가지 않고 슬롯을 순회할 수 있어 `box_in_order`보다 4.0배 빠릅니다.
- 연결 순서가 무작위이면 두 방식의 차이가 없습니다(0.96~1.09배). 의존적인 로드가 캐시를 벗어나는 비용이 지배하므로, 아레나만으로 무작위 접근의 지연 시간은 줄어들지 않습니다. 이때는 순회 순서에 맞춰 노드를 삽입하는 것이 효과적입니다.

재현:

```sh
AVOCET_ARENA_BENCH_N=2097152 cargo test --release -p avocet-rt --test rt_arena_locality_bench -- --nocapture
AVOCET_ARENA_BENCH_N=65536 cargo test --release -p avocet-rt --test rt_arena_locality_bench -- --nocapture
```

`cargo test`의 기본값은 32,768개 노드로, 다섯 방식의 합계가 같은지만 확인합니다.

## Avocet 그래프 벤치마크 (`tests/benchmarks/cpu/arena_graph.avo`)

120×120 격자 그래프(정점 14,400개, 방향 간선 57,120개)를 `Pool<Vertex>`에 만들고, `Id<Vertex>` 간선을 따라 너비 우선 탐색을 20회 반복합니다. 거리 합계는 닫힌 식 `H·W·(W−1)/2 + W·H·(H−1)/2 = 1,713,600`과 비교합니다.

| 빌드 | 출력 | 실행 시간(프로세스 시작 포함, 3회 중앙값) |
| :--- | :--- | ---: |
| Debug (Cranelift AOT) | `vertices=14400 bfs_sum=1713600 ok=true` | 61.6 ms |
| `--release` | `vertices=14400 bfs_sum=1713600 ok=true` | 50.2 ms |

`crates/avocet-cli/tests/std_core_arena_e2e.rs`가 두 빌드의 출력을 검사하고 실행 시간을 출력합니다. 현재 Cranelift 코드 생성기는 해제(drop) 코드를 내보내지 않으므로, 이 수치에는 해제 비용이 들어 있지 않습니다.
