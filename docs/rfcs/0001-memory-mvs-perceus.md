# RFC-0001: 값 의미론(MVS) + Perceus 기반 메모리 관리 아키텍처

- **상태**: Frozen (Phase 1 — `v0.1.0-alpha.2`)
- **관련 크레이트**: `avocet-mir`, `runtime/avocet-rt`

## 개요

Avocet은 **가변 값 의미론(Mutable Value Semantics, MVS)**으로 참조의 수명 문제를 원천 제거하고, **Perceus(정밀 참조 카운팅 + 메모리 재사용 분석)**로 가비지 컬렉터(GC) 없이 C급 성능을 달성합니다.

Rust의 빌림 검사기가 복잡한 이유는 "참조(포인터)를 구조체나 반환값에 저장하면서 동시에 가변성과 수명(`'a`)을 추적"하기 때문입니다. Avocet은 참조를 함수 호출 경계에만 존재하는 **2급 시민(Second-Class Reference)**으로 제한함으로써, 명시적 라이프타임 문법과 순환 참조(Cycle) 문제를 동시에 해결합니다.

| 비교 항목 | Rust (Borrow Checker) | Swift / Python (일반 ARC) | Avocet (MVS + Perceus) |
| :--- | :--- | :--- | :--- |
| **명시적 라이프타임 (`'a`)** | 필수 (복잡한 구조체·반환 시) | 불필요 | **불필요** |
| **순환 참조 (메모리 누수)** | `Rc`/`RefCell` 사용 시 발생 | 발생 (`weak` 수동 관리 필요) | **문법적으로 원천 차단** |
| **해제 시점 (Liveness)** | 스코프 종료 시 (`Drop`) | 스코프 종료 시 | **마지막 사용 직후 즉시 해제** |
| **제자리 갱신 (In-Place)** | 수동 `&mut`로 보장 | CoW 체크 (수동 구현 필요) | **컴파일러 자동 재사용 (FBIP)** |
| **원자적 RC 오버헤드** | `Arc` 사용 시만 발생 | 모든 객체에 기본 적용 (느림) | **스레드 경계 넘을 때만 승격** |

---

## 1. 1계층: 가변 값 의미론 (Mutable Value Semantics)

개발자 관점에서 Avocet의 모든 데이터는 **독립된 값**으로 동작합니다. 변수를 대입하거나 함수에 넘기면 논리적으로 복사된 것처럼 보이지만, 실제 물리적 복사는 컴파일러가 꼭 필요할 때만 수행합니다.

### 1.1. 2급 참조와 순환 참조의 원천 차단

- **저장 불가 규칙**: Avocet의 안전한 코드에서는 참조(포인터)를 구조체 필드에 저장하거나 함수의 반환값으로 내보낼 수 없습니다. 참조는 오직 함수의 매개변수(`mut` 또는 암묵적 읽기 전용 빌림)로만 잠시 존재합니다.
- **결과**: 힙(Heap) 객체 그래프가 항상 **비순환 방향 그래프(DAG)** 형태를 유지합니다. 참조 카운팅의 최대 약점인 순환 참조가 발생하지 않으므로, 별도의 Cycle Collector(GC)가 필요 없습니다.

### 1.2. 배타적 가변 접근 (Exclusive Access)

라이프타임 추적 대신, 컴파일러는 함수 호출 지점에서 *"동일한 변수가 동시에 두 곳 이상에 `mut`로 전달되지 않았는지"*만 검사합니다.

```avocet
fn swap_add(a: mut i64, b: mut i64) {
    a += b
}

fn demo() {
    let mut x = 10
    let mut y = 20
    swap_add(x, y) // 정상: 서로 다른 메모리 영역
    swap_add(x, x) // 컴파일 에러(E2041): 'x'에 대한 동시 가변 접근(Aliasing) 금지
}
```

이 단일 규칙만으로 데이터 레이스(Data Race)와 이터레이터 무효화(Iterator Invalidation)를 100% 컴파일 타임에 차단합니다.

---

## 2. 2계층: Perceus 정밀 참조 카운팅 & 재사용 분석

Perceus는 Microsoft Research(Koka 언어)에서 증명된 메모리 관리 알고리즘으로, 일반 참조 카운팅(ARC)의 성능 한계를 세 가지 정적 분석 패스로 돌파합니다.

### 2.1. 정확 수명 분석 (Exact Liveness)

일반 ARC는 변수가 블록(`}`)을 빠져나갈 때 카운트를 줄이지만, Perceus는 **변수가 마지막으로 읽히는 명령어 직후**에 `drop`을 삽입합니다.

- 불필요한 메모리 점유 시간이 0에 수렴합니다.
- 변수의 참조 카운트가 예상보다 훨씬 빨리 1(단독 소유 상태)로 떨어져, 제자리 메모리 재사용 성공률이 극대화됩니다.

### 2.2. 빌림 매개변수 추론 (Borrowing Inference)

함수 호출 시마다 참조 카운트를 올렸다 내리는(`dup`/`drop`) 오버헤드를 막기 위해, Avocet 컴파일러는 모든 읽기 전용 매개변수를 기본적으로 소유권 이전 없는 **빌림(Borrowed)**으로 컴파일합니다.

- 피호출 함수가 인자를 단순히 읽기만 한다면 RC 증감 명령이 단 하나도 생성되지 않습니다.
- 인자를 전역 변수나 반환 구조체에 저장(Escape)하는 경우에만 컴파일러가 자동으로 해당 지점에 `dup`을 삽입합니다.

### 2.3. 재사용 분석과 FBIP (Functional But In-Place)

컴파일러의 MIR(Mid-level IR) 패스는 `drop(old_obj)`과 동일한 크기의 `alloc(new_obj)` 쌍을 찾아 **재사용 토큰(Reuse Token)**으로 결합합니다.

- **단독 소유 (`rc == 1`)**: `free`와 `malloc`을 호출하지 않고, 기존 객체의 메모리 주소에 바뀐 필드만 제자리 덮어쓰기(In-place update)합니다. C의 포인터 직접 수정과 기계어 수준에서 동일합니다.
- **공유 소유 (`rc > 1`)**: 다른 변수가 이 데이터를 보고 있으므로, 기존 카운트만 1 감소시키고 새 메모리를 할당해 복사합니다(자동 Copy-on-Write).

---

## 3. 컴파일러 MIR 변환 추적 (실제 동작 예시)

### 3.1. Avocet 원본 코드 (라이프타임·포인터 없음)

```avocet
struct Node {
    val: i64
    next: Node?
}

fn increment_head(node: Node) -> Node {
    return Node { val: node.val + 1, next: node.next }
}
```

### 3.2. Perceus MIR 변환 결과 (컴파일러 내부)

```text
fn increment_head(node: owned Node) -> Node:
    %v     = load node.val
    %n     = load node.next
    dup(%n)                         // 자식 노드는 유지되므로 카운트 증가
    %token = drop_reuse(node)       // node의 마지막 사용 -> 재사용 토큰 획득
    %new_v = add %v, 1
    %res   = alloc_at(%token, Node) // 토큰이 유효(rc==1)하면 malloc 생략
    store %res.val, %new_v
    store %res.next, %n
    return %res
```

### 3.3. 최종 최적화 결과 (LLVM 내려보내기 직전 의사 C 코드)

컴파일러는 `node.next`가 그대로 `res.next`로 이동하는 것을 감지해 `dup(%n)`과 `drop(node.next)`를 서로 상쇄(RC Elision)합니다.

```c
Node* increment_head(Node* node) {
    if (__builtin_expect(node->rc == 1, 1)) {
        // Fast Path: malloc/free 없음, 원자적 연산 없음, 단 1개의 덧셈 명령
        node->val += 1;
        return node;
    } else {
        // Slow Path: 다른 곳에서 공유 중일 때만 새 할당 (Copy-on-Write)
        node->rc -= 1;
        Node* res = avocet_alloc(sizeof(Node));
        res->rc = 1;
        res->val = node->val + 1;
        res->next = avocet_dup(node->next);
        return res;
    }
}
```

---

## 4. C급 성능을 위한 메모리 레이아웃 및 4대 최적화

### 4.1. 초경량 64비트 객체 헤더 설계

힙에 할당되는 모든 Avocet 객체는 **8바이트 단일 헤더**를 가집니다.

| 비트 범위 | 크기 | 필드명 | 역할 |
| :--- | :--- | :--- | :--- |
| `0 .. 59` | 60 bit | `ref_count` | 참조 카운트 (`0` = 단독 소유, 분기 예측 최적화) |
| `60 .. 61` | 2 bit | `kind` | `00`: 스레드 로컬(비원자적), `01`: 공유됨(원자적), `10`: 정적 상수(RC 무시) |
| `62 .. 63` | 2 bit | `flags` | 핀 고정(FFI), 디버그 불변식 체크 여부 |

### 4.2. 스레드 로컬 비원자적 RC와 자동 승격

- Avocet 객체는 생성 시 `kind = 00`(스레드 로컬)으로 시작합니다. 단일 스레드 내에서는 일반 정수 덧셈(`add [rax], 1`)만 수행해 캐시 라인 잠금(`LOCK XADD`) 비용이 거의 0입니다.
- 객체가 `task.scope`의 `spawn` 경계를 넘어 다른 스레드로 전달되는 순간에만, 컴파일러가 삽입한 경계 함수가 해당 객체 트리의 `kind` 비트를 `01`(원자적)로 일괄 승격(Promotion)합니다.

### 4.3. 탈출 분석 (Escape Analysis) 및 스택 승격

함수 밖으로 탈출하지 않는 로컬 구조체나 짧은 배열은 힙 할당 자체를 제거하고 스택 프레임에 직접 배치합니다. 이 경우 헤더와 RC 연산이 100% 삭제됩니다.

### 4.4. RC 상쇄 (Elision) 및 지연 해제 (Deferred Drop)

- 연속된 `dup(x)`와 `drop(x)` 쌍은 MIR 패스에서 소거합니다.
- 거대한 트리나 리스트가 한꺼번에 해제될 때 스택 오버플로나 프레임 드랍이 발생하지 않도록, 해제 대상 포인터를 스레드 로컬 프리리스트(Free-list)에 넣고 점진적으로 회수합니다.

---

## 5. 예외 케이스 대응

### 5.1. 순환 자료구조 (그래프, 이중 연결 리스트, DOM 트리)

2급 참조 규칙 때문에 노드가 서로 포인터로 가리키는 구조는 직접 만들 수 없습니다. 대신 Avocet 표준 라이브러리는 **세대 인덱스 기반 아레나(`std.arena.Pool<T>`)**를 1급 패턴으로 제공합니다.

- 노드들은 연속된 배열(Pool)에 저장되고, 노드 간 연결은 포인터 대신 가벼운 값 타입 핸들(`Id<Node>`)로 표현합니다.
- 순환 참조 누수가 원천적으로 없으며 CPU 캐시 지역성(Cache Locality)이 포인터 기반 그래프보다 높습니다.

### 5.2. 제로 코스트 FFI 경계 규칙

- **Avocet → C 호출**: C 함수로 버퍼 포인터를 넘길 때 헤더의 `pinned` 비트를 활성화해 호출 기간 중 메모리 이동/해제를 막고, `defer` 시점에 자동 해제합니다.
- **C/Python → Avocet**: 외부 메모리를 복사 없이 읽기 전용 슬라이스(`View<T>`)로 감싸되, 2급 참조 규칙을 적용해 해당 스코프 밖으로 탈출하지 못하게 컴파일 타임에 보장합니다. (상세: [RFC-0004](0004-zero-cost-ffi.md))
