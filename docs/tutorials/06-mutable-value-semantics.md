# 06. 가변 값 의미론

[이전 장](05-option-and-result.md) · [목차](README.md) · [다음 장](07-contracts-and-defer.md)

## 독립적인 값과 호출자의 변경

Avocet에서 값을 다른 바인딩에 대입하면 각 바인딩은 독립적인 값처럼 동작합니다. 읽기만 하는 함수에는 일반 매개변수를 쓰고, 호출자가 가진 값을 직접 바꾸는 함수에는 `이름: mut 타입`을 씁니다.

`values-in-motion.avo`로 저장합니다.

```avocet
struct Counter {
    count: i64
}

fn read(counter: Counter) -> i64 {
    return counter.count
}

fn increase(counter: mut Counter, amount: i64) {
    counter.count += amount
}

fn move_one(source: mut i64, target: mut i64) {
    source -= 1
    target += 1
}

test "reassigning an integer preserves the original" {
    let original = 4
    let mut updated = original
    updated += 3
    assert original == 4
    assert updated == 7
}

test "changing a separately constructed record preserves the original" {
    let original = Counter { count: 4 }
    let mut updated = Counter { count: read(original) }
    increase(updated, 3)
    assert read(original) == 4
    assert read(updated) == 7
}

test "two independent mutable arguments" {
    let mut available = 4
    let mut reserved = 1
    move_one(available, reserved)
    assert available == 3
    assert reserved == 2
}
```

```sh
avocet test values-in-motion.avo
```

`increase(updated, 3)`에서 가변 접근은 함수 선언에 드러나며, 호출에는 변수 이름을 그대로 넘깁니다. 호출이 끝난 뒤 `updated`의 필드에는 새 값이 있고, `original`의 필드는 이전 값을 유지합니다. 현재 Cranelift JIT에서 구조체를 그대로 대입한 뒤 가변 함수에 넘기면 원본 필드에도 변경이 관찰되는 경우가 있습니다. 이 실습에서는 이전 필드 값으로 새 구조체를 생성합니다.

## 배타적 가변 접근

다음 `shared-target.avo`는 한 위치를 동시에 두 가변 매개변수로 넘겼을 때의 진단을 보여 줍니다.

```avocet
fn move_one(source: mut i64, target: mut i64) {
    source -= 1
    target += 1
}

test "overlapping mutable arguments" {
    let mut available = 4
    move_one(available, available)
}
```

```sh
avocet check shared-target.avo
```

컴파일러는 두 인자가 같은 저장 위치를 가리키므로 `E2041`을 보고합니다. 이체를 표현하려면 출발지와 도착지를 각각 선언하세요. 변경 대상을 불변 `let`으로 선언했다면 가변 접근에 필요한 `let mut`를 확인하세요.

## Perceus가 값을 관리하는 방식

값의 독립성은 코드에서 관찰되는 규칙입니다. Perceus는 마지막 사용 지점을 추적하고, 읽기 전용 호출에 빌림을 추론해 참조 카운트 조작을 줄입니다. 새 값에 이전 저장 공간을 안전하게 재사용할 수 있을 때는 FBIP(Functional But In-Place) 최적화를 적용할 수 있습니다. 메모리 주소나 재사용 횟수에 의존하지 않고, 예제처럼 변경 전후의 값을 테스트하면 이 규칙을 직접 확인할 수 있습니다. [RFC-0001](../rfcs/0001-memory-mvs-perceus.md)

## 연습

`values-in-motion.avo`에 서로 다른 두 필드를 가진 구조체를 만들고, 가변 메서드로 한 필드만 바꾸세요. 변경 전 값에서 만든 독립 사본과 나머지 필드의 값을 각각 단언하세요.
