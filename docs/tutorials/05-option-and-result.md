# 05. 값의 부재와 실패

[이전 장](04-collections-and-data.md) · [목차](README.md) · [다음 장](06-mutable-value-semantics.md)

## Option으로 값의 부재 표현하기

`T?`는 `Option<T>`의 축약형입니다. 값이 있으면 `Some(value)`, 없으면 `none`입니다. `a ?? b`는 `a` 안에 값이 있으면 그 값을, 없으면 기본값 `b`를 돌려줍니다. 식 뒤에 붙는 `?`는 값을 꺼내고, `none`이면 현재 함수에서 즉시 `none`을 반환합니다.

아래 두 블록을 순서대로 `outcomes.avo`에 저장합니다.

```avocet
fn first_score(scores: [i64]) -> i64? {
    if scores.len == 0 {
        return none
    }
    return Some(scores[0])
}

fn first_with_bonus(scores: [i64], bonus: i64) -> i64? {
    let score = first_score(scores)?
    return Some(score + bonus)
}

test "optional score" {
    assert (first_with_bonus([10, 5], 2) ?? -1) == 12
    assert (first_with_bonus([], 2) ?? -1) == -1

    let empty = match first_score([]) {
        Some(_) => false
        none => true
    }
    assert empty
}
```

빈 리스트일 때는 인덱싱에 도달하기 전에 `none`을 반환합니다. `first_with_bonus`의 반환 타입도 `i64?`이므로 호출 결과의 부재를 그대로 전파할 수 있습니다.

## Result로 실패 이유 전달하기

`Result<T, E>`는 결과가 `Ok(value)`이거나 `Err(error)`임을 표현합니다. 아래 함수는 포트 번호의 허용 범위를 확인하고, 실패한 경우 입력값을 오류에 담습니다.

```avocet
enum PortError {
    OutsideRange(i64)
}

fn validate_port(port: i64) -> Result<i64, PortError> {
    if port < 1 or port > 65535 {
        return Err(PortError.OutsideRange(port))
    }
    return Ok(port)
}

fn endpoint(port: i64) -> Result<str, PortError> {
    let valid_port = validate_port(port)?
    return Ok("localhost:{valid_port}")
}

fn describe_port(port: i64) -> str {
    return match endpoint(port) {
        Ok(address) => address
        Err(PortError.OutsideRange(value)) => "invalid port: {value}"
    }
}

test "valid ports and specific failures" {
    assert describe_port(8080) == "localhost:8080"
    assert describe_port(1) == "localhost:1"
    assert describe_port(65535) == "localhost:65535"
    assert describe_port(0) == "invalid port: 0"
    assert describe_port(65536) == "invalid port: 65536"
}
```

```sh
avocet test outcomes.avo
```

`endpoint`에서 `?`는 성공 시 `i64`를 꺼내고, 실패 시 같은 `PortError`를 호출자에게 돌려줍니다. 오류를 사용자에게 보여 주는 함수인 `describe_port`에서 `match`로 성공값과 실패 원인을 각각 처리합니다. 패턴은 `Err`, `OutsideRange`, 그 안의 정수 순서로 값을 분해합니다.

## 연습

포트 `25`를 예약된 값으로 처리해 보세요. `PortError.Reserved`를 추가하고, `describe_port(25)`가 `"reserved port"`를 반환한다는 단언을 추가하세요. 기존 경계 테스트도 계속 통과해야 합니다.
