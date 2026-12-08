# 04. 컬렉션과 데이터 모델

[이전 장](03-functions-and-control-flow.md) · [목차](README.md) · [다음 장](05-option-and-result.md)

## 리스트와 튜플

리스트 `[T]`는 같은 타입의 원소를 순서대로 저장합니다. 인덱스는 0부터 시작합니다. 튜플 `(A, B)`은 개수가 정해진 값들을 위치로 묶으며, 각 위치의 타입이 달라도 됩니다.

아래 두 블록을 순서대로 `inventory.avo`에 저장합니다.

```avocet
test "list append and index assignment" {
    let mut stock: [i64] = [4, 7]
    stock.push(3)
    stock[1] = 8
    assert stock.len == 3
    assert stock[0] == 4
    assert stock[1] == 8
    assert stock[2] == 3
}

fn stock_summary() -> (str, i64) {
    return ("book", 3)
}

test "read a tuple returned by a function" {
    let order = stock_summary()
    assert order.0 == "book"
    assert order.1 == 3
}
```

`stock[1]`을 바꾸려면 `stock`이 가변이어야 합니다. 인덱스로 읽기 전에 길이와 범위를 확인하세요. 튜플의 `.0`과 `.1`은 각각 첫째와 둘째 위치의 값입니다. `stock_summary`처럼 두 결과를 함께 반환할 때 쓸 수 있습니다.

## 구조체와 열거형

필드의 의미를 이름으로 표현하려면 구조체를 사용합니다. 서로 구별되는 상태를 모델링할 때는 열거형을 사용하고, 경우에 따라 상태에 값을 담을 수 있습니다.

```avocet
struct Line {
    label: str
    unit_price: i64
    quantity: i64 = 1
}

impl Line {
    fn subtotal(self) -> i64 {
        return self.unit_price * self.quantity
    }
}

enum Shipment {
    Pending
    Ready(i64)
    Held(str)
}

fn describe(shipment: Shipment) -> str {
    return match shipment {
        Shipment.Pending => "pending"
        Shipment.Ready(boxes) => "ready: {boxes}"
        Shipment.Held(reason) => "held: {reason}"
    }
}

test "default quantity and methods" {
    let sample = Line { label: "book", unit_price: 9 }
    let bulk = Line { label: "pen", unit_price: 2, quantity: 5 }
    assert sample.label == "book"
    assert sample.subtotal() == 9
    assert bulk.subtotal() == 10
}

test "all shipment states" {
    assert describe(Shipment.Pending) == "pending"
    assert describe(Shipment.Ready(3)) == "ready: 3"
    assert describe(Shipment.Held("address")) == "held: address"
}
```

```sh
avocet test inventory.avo
```

`Line`에서 `quantity`를 생략하면 기본값 `1`이 들어갑니다. `impl Line` 안의 `subtotal`은 `self`로 호출 대상의 필드를 읽습니다. `match`는 선택된 분기의 값을 반환하며, `Shipment.Ready(boxes)`는 변형 안의 정수를 `boxes`에 묶습니다. 모든 변형을 열거하면 새 상태를 추가할 때 기존 분기에서 빠진 경우를 컴파일러가 알려 줍니다.

## 연습

`Shipment`에 `Delivered`를 추가하고 먼저 `avocet check inventory.avo`를 실행해 누락된 분기를 찾으세요. 이어 `describe`가 `"delivered"`를 반환하도록 분기와 단언을 추가하세요.
