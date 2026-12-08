# 03. 함수와 제어 흐름

[이전 장](02-values-and-types.md) · [목차](README.md) · [다음 장](04-collections-and-data.md)

## 조건으로 값 선택하기

함수는 `fn 이름(매개변수: 타입) -> 반환타입`으로 선언합니다. 반환할 값이 없는 함수는 01장의 `main`처럼 `->`를 생략합니다. `if`를 표현식으로 사용할 때는 각 분기의 마지막 표현식이 그 분기의 값입니다. 조건을 조합할 때는 `and`, `or`, `not`을 사용합니다.

아래 두 코드 블록을 순서대로 같은 `control.avo`에 저장합니다.

```avocet
fn delivery_fee(total: i64, member: bool, remote: bool) -> i64 {
    let free_delivery = (member or total >= 50) and not remote
    let fee = if free_delivery {
        0
    } else if remote {
        12
    } else {
        5
    }
    return fee
}

test "delivery rule boundaries" {
    assert delivery_fee(49, false, false) == 5
    assert delivery_fee(50, false, false) == 0
    assert delivery_fee(20, true, false) == 0
    assert delivery_fee(100, true, true) == 12
}
```

## 조건으로 반복하기와 원소를 순회하기

`while`은 조건이 참인 동안 블록을 반복합니다. `for item in items`는 리스트에서 원소를 차례로 꺼냅니다. 아래에서는 같은 누적 패턴을 두 방식으로 사용합니다.

```avocet
fn sum_to(limit: i64) -> i64 {
    let mut next = 1
    let mut total = 0
    while next <= limit {
        total += next
        next += 1
    }
    return total
}

fn sum_positive(values: [i64]) -> i64 {
    let mut total = 0
    for value in values {
        if value > 0 {
            total += value
        }
    }
    return total
}

test "while and for loops" {
    assert sum_to(4) == 10
    assert sum_to(0) == 0
    assert sum_positive([-2, 3, 0, 5]) == 8
    assert sum_positive([]) == 0
}
```

```sh
avocet test control.avo
```

`sum_to(4)`는 `1 + 2 + 3 + 4`를 계산합니다. `next`의 갱신이 있어야 조건이 거짓이 되는 시점에 도달합니다. `sum_positive([])`에서는 반복문 본문을 한 번도 실행하지 않아 초기값 `0`이 반환됩니다. 빈 리스트의 원소 타입은 이 호출의 매개변수 `[i64]`에서 알 수 있습니다.

## 연습

`sum_to`를 참고해 `count_even_to(limit: i64) -> i64`를 작성하세요. `next % 2 == 0`인 회차만 세면 `count_even_to(5)`는 `2`, `count_even_to(0)`은 `0`입니다.
