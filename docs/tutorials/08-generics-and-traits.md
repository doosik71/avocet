# 08. 제네릭과 트레이트

[이전 장](07-contracts-and-defer.md) · [목차](README.md) · [다음 장](09-modules-and-packages.md)

## 타입 매개변수로 동작 재사용하기

`<T>`를 붙이면 여러 타입에 같은 구현을 사용할 수 있습니다. 호출할 때 `T`는 인자로부터 추론될 수 있습니다. 아래 `choose`는 두 값 중 하나를 고를 뿐, 값의 세부 타입을 알 필요가 없습니다.

아래 두 블록을 순서대로 `generic-report.avo`에 저장합니다.

```avocet
fn choose<T>(use_first: bool, first: T, second: T) -> T {
    if use_first {
        return first
    }
    return second
}

test "one function works with numbers and strings" {
    assert choose(true, 12, 20) == 12
    assert choose(false, "draft", "ready") == "ready"
}
```

## 트레이트로 필요한 동작 선언하기

제네릭 함수에서 특정 메서드를 호출하려면 타입에 어떤 동작이 있어야 하는지 선언합니다. 트레이트 `Summary`는 `summary` 메서드를 요구하고, `impl Summary for ...`가 타입마다 구체적인 동작을 제공합니다.

```avocet
trait Summary {
    fn summary(self) -> str
}

struct Count {
    items: i64
}

struct Note {
    body: str
}

impl Summary for Count {
    fn summary(self) -> str {
        return "items={self.items}"
    }
}

impl Summary for Note {
    fn summary(self) -> str {
        return "note={self.body}"
    }
}

fn render<T: Summary>(value: T) -> str {
    let content = value.summary()
    return "[{content}]"
}

test "one renderer uses each type's implementation" {
    assert render(Count { items: 7 }) == "[items=7]"
    assert render(Note { body: "packed" }) == "[note=packed]"
}
```

```sh
avocet test generic-report.avo
```

`render`의 `T: Summary` 제약은 컴파일러가 `value.summary()`를 검사하는 데 필요한 정보입니다. 호출 지점에서는 각각 `Count`와 `Note`의 구현이 선택됩니다. 컴파일러는 사용되는 구체 타입에 맞게 제네릭 함수를 단형화할 수 있습니다.

## 연습

테스트에 `render(42)`를 잠시 추가해 트레이트 제약 진단을 확인하세요. 이어서 `Score` 구조체를 만들고 `Summary`를 구현해 `render(Score { points: 42 })`가 `"[score=42]"`를 반환하도록 검증하세요.
