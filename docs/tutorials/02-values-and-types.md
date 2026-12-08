# 02. 값과 타입

[이전 장](01-getting-started.md) · [목차](README.md) · [다음 장](03-functions-and-control-flow.md)

## 바인딩과 상수

`let`은 이름에 값을 묶습니다. 초기값이 있는 지역 변수는 보통 타입을 추론할 수 있습니다. 값을 다시 대입할 때는 선언에 `let mut`를 사용합니다. 여러 곳에서 쓰는 고정값은 최상위 `const`로 두고 타입을 명시할 수 있습니다.

`values.avo`로 저장합니다.

```avocet
const POINTS_PER_BOX: i64 = 12

fn invoice(boxes: i64, price_per_point: f64) -> f64 {
    let points = boxes * POINTS_PER_BOX
    return f64(points) * price_per_point
}

fn progress(done: i64, total: i64) -> str {
    let finished = done == total
    return "{done}/{total}, complete={finished}"
}

test "constant and explicit number conversion" {
    assert invoice(3, 0.5) == 18.0
    assert invoice(0, 0.5) == 0.0
}

test "mutable binding and interpolation" {
    let mut packed = 0
    packed += 2
    packed += 1
    assert progress(packed, 4) == "3/4, complete=false"
    assert progress(packed, 3) == "3/3, complete=true"
}
```

```sh
avocet test values.avo
```

| 타입 | 의미 | 예 |
| --- | --- | --- |
| `i8`, `i16`, `i32`, `i64` | 부호 있는 정수 | `let delta: i64 = -3` |
| `u8`, `u16`, `u32`, `u64` | 부호 없는 정수 | `let retries: u32 = 3` |
| `f32`, `f64` | 부동소수점 | `let rate: f64 = 0.5` |
| `bool` | 참·거짓 | `let finished = false` |
| `str` | UTF-8 문자열 | `let label = "Avocet"` |

`invoice`에서 `points`는 `i64`입니다. `f64(points)`로 바꾼 뒤 `f64` 단가와 곱합니다. 문자열 보간은 `progress`처럼 정수와 불리언을 한 문자열에 담을 때 편리합니다. 문자열의 내용 비교에는 `==`를 씁니다.

## 타입 오류 읽기

아래 파일 `mixed-number.avo`는 숫자 타입이 다른 대입에서 발생하는 오류를 보여 줍니다.

```avocet
fn as_price(points: i64) -> f64 {
    let price: f64 = points
    return price
}
```

```sh
avocet check mixed-number.avo
```

`f64`를 기대하는 위치에 `i64` 값이 들어가 `E4001`이 표시됩니다. `let price: f64 = f64(points)`로 고치면 검사를 통과합니다. 정수와 부동소수점의 범위와 정밀도는 서로 다르므로, 큰 정수까지 다루는 코드에서는 변환 결과를 경계값으로 테스트하세요.

## 연습

`values.avo`에 상자당 포인트가 적용되는 경계 사례를 하나 추가하세요. 상자 1개와 포인트당 단가 `1.5`를 넣었을 때 `18.0`이 나와야 합니다. `packed`에서 `mut`를 잠시 빼고 검사하면 대입 위치에 `E2042`가 표시됩니다.
