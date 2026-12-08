# 09. 모듈과 패키지

[이전 장](08-generics-and-traits.md) · [목차](README.md) · [다음 장](10-diagnostics-and-builds.md)

프로그램이 커지면 함수들을 파일별로 나누고, 여러 프로그램에서 공유하는 코드는 라이브러리 패키지로 묶을 수 있습니다. 이번 장에서는 `pricing` 라이브러리와 이를 사용하는 `checkout` 프로그램을 만듭니다.

## 두 패키지 만들기

빈 실습 폴더에서 다음 명령을 실행합니다.

```sh
avocet pkg init pricing --lib
avocet pkg init checkout
```

```text
pricing/
  Avocet.toml
  src/lib.avo
checkout/
  Avocet.toml
  src/main.avo
```

`Avocet.toml`에는 패키지 이름과 버전, 의존성 등이 들어갑니다. 아래 코드로 `pricing/src/lib.avo`를 교체합니다.

```avocet
fn subtotal(quantity: i64, unit_price: i64) -> i64 {
    return quantity * unit_price
}

pub fn quote(quantity: i64, unit_price: i64, shipping: i64) -> i64 {
    return subtotal(quantity, unit_price) + shipping
}

test "library includes shipping" {
    assert quote(3, 4, 5) == 17
}
```

`pub`를 붙인 `quote`는 다른 모듈에서 호출할 수 있습니다. `subtotal`은 이 파일의 구현에 쓰는 비공개 함수입니다. 아래 코드로 `checkout/src/main.avo`를 교체합니다.

```avocet
use pricing as p

fn cart_total() -> i64 {
    return p.quote(3, 4, 5)
}

pub fn main() {
    let total = cart_total()
    print("total={total}")
}

test "checkout uses the library" {
    assert cart_total() == 17
}
```

`use pricing as p`는 `pricing` 모듈을 가져와 이 파일에서 `p`라는 이름으로 사용합니다. 내보낸 함수에는 `p.quote`처럼 점으로 접근합니다.

## 로컬 의존성 연결하기

`pricing`과 `checkout`이 나란히 있는 폴더에서 다음 명령을 실행합니다.

```sh
avocet pkg add pricing --path ../pricing --manifest-path checkout/Avocet.toml
avocet pkg tree --manifest-path checkout/Avocet.toml
avocet pkg lock --check --manifest-path checkout/Avocet.toml
avocet test pricing
avocet test checkout
avocet run checkout
```

로컬 의존성의 `../pricing`은 `checkout/Avocet.toml`이 있는 폴더를 기준으로 해석합니다. `pkg add`는 매니페스트에 의존성을 기록하고 `checkout/Avocet.lock`을 생성합니다. 매니페스트가 사용할 의존성을 선언하면 잠금 파일은 실제로 해석한 의존성을 기록합니다. `pkg tree`에서는 `checkout` 아래에 `pricing`이 표시되고, `run`의 표준 출력은 `total=17`입니다.

## 연습

`pricing`에 공개 함수 `quote_without_shipping(quantity: i64, unit_price: i64) -> i64`를 추가해 `subtotal`을 재사용하세요. 주문량 3과 단가 4를 넘기는 `checkout`의 새 테스트는 `12`를 기대해야 합니다. 의존 패키지를 수정한 후에는 `avocet pkg lock --manifest-path checkout/Avocet.toml`로 잠금 파일을 갱신하고 다시 검사하세요.
