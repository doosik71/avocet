# 07. 계약과 자원 정리

[이전 장](06-mutable-value-semantics.md) · [목차](README.md) · [다음 장](08-generics-and-traits.md)

## 계약이 있는 출금과 실패를 반환하는 경계

`requires`는 함수를 호출하기 전에 만족해야 할 조건입니다. `ensures`는 정상 반환 시의 조건이며, `old(expr)`는 함수 입구의 값, `result`는 반환값을 가리킵니다. 구조체의 `invariant`에는 타입이 유지할 조건을 적습니다. 이 예제는 초기 잔액을 직접 설정하고 출금 전 가드와 테스트로 잔액의 범위를 확인합니다. 현재 JIT에서는 구조체 리터럴을 생성하는 지점의 불변식 검사를 기대할 수 없습니다.

아래 두 블록을 순서대로 `withdrawal.avo`에 저장합니다.

```avocet
struct Account {
    balance: i64
    invariant balance >= 0
}

enum WithdrawalError {
    NonPositive
    Insufficient
}

fn debit(balance: mut i64, amount: i64) -> i64
    requires amount > 0
    requires balance >= amount
    ensures balance == old(balance) - amount
    ensures result == balance
{
    balance -= amount
    return balance
}

fn withdraw(account: mut Account, amount: i64) -> Result<i64, WithdrawalError> {
    if amount <= 0 {
        return Err(WithdrawalError.NonPositive)
    }
    if account.balance < amount {
        return Err(WithdrawalError.Insufficient)
    }
    let mut balance = account.balance
    let remaining = debit(balance, amount)
    account.balance = balance
    return Ok(remaining)
}

test "full withdrawal leaves zero" {
    let mut account = Account { balance: 100 }
    assert (withdraw(account, 100) ?? -1) == 0
    assert account.balance == 0
}

test "invalid withdrawals preserve the balance" {
    let mut account = Account { balance: 100 }
    let zero_rejected = match withdraw(account, 0) {
        Err(WithdrawalError.NonPositive) => true
        _ => false
    }
    let limit_rejected = match withdraw(account, 101) {
        Err(WithdrawalError.Insufficient) => true
        _ => false
    }
    assert zero_rejected and limit_rejected
    assert account.balance == 100
}
```

입력 오류는 `withdraw`에서 결과값으로 전달합니다. 두 가드를 통과한 뒤에만 `debit`를 호출하기 때문에 호출 시점에 사전 조건이 성립합니다. 이 예제는 JIT에서 가변 인자로 전달할 수 있는 지역 변수 `balance`를 사용하고, 호출 뒤 새 값을 필드에 기록합니다. 사후 조건과 단언으로 반환값과 잔액을 각각 확인할 수 있습니다.

## defer로 종료 경로 통합하기

`defer`는 현재 블록을 빠져나갈 때 동작을 실행하도록 등록합니다. 여러 개를 등록하면 마지막에 등록한 것부터 실행합니다. 여기서는 정리 순서를 리스트에 기록해 정상 반환과 `?` 조기 반환에서 같은 정리가 이뤄지는지 확인합니다.

```avocet
fn audited_withdrawal(
    account: mut Account,
    events: mut [i64],
    amount: i64,
) -> Result<i64, WithdrawalError> {
    events.push(10)
    defer events.push(40)
    defer events.push(30)
    let balance = withdraw(account, amount)?
    events.push(20)
    return Ok(balance)
}

test "success records work and cleanup in order" {
    let mut account = Account { balance: 100 }
    let mut events: [i64] = []
    assert (audited_withdrawal(account, events, 40) ?? -1) == 60
    assert events.len == 4
    assert events[0] == 10 and events[1] == 20
    assert events[2] == 30 and events[3] == 40
}

test "early error skips work and still runs cleanup" {
    let mut account = Account { balance: 100 }
    let mut events: [i64] = []
    assert (audited_withdrawal(account, events, 101) ?? -1) == -1
    assert account.balance == 100
    assert events.len == 3
    assert events[0] == 10 and events[1] == 30 and events[2] == 40
}
```

```sh
avocet test withdrawal.avo
```

성공하면 `10, 20, 30, 40`이 기록됩니다. 실패 시 `?`에서 바로 반환하므로 `20`을 건너뛰고 `10, 30, 40`이 기록됩니다. 실제 자원도 한 곳에서 획득 직후 정리 동작을 등록하면 여러 종료 경로에 같은 정리 코드를 복제할 필요가 줄어듭니다.

## 계약 위반 관찰하기

`contract-failure.avo`에는 사전 조건을 어기는 테스트를 저장합니다.

```avocet
fn positive_double(value: i64) -> i64
    requires value > 0
{
    return value * 2
}

test "call violates the precondition" {
    let _doubled = positive_double(0)
}
```

```sh
avocet check contract-failure.avo
avocet test contract-failure.avo
```

정적 검사는 통과하며, 테스트가 호출을 실행하면 사전 조건 위반 `E3012`가 발생합니다. 호출 전 입력 범위를 확인하면 같은 계약을 보존하면서 실패를 `Result`로 전달할 수 있습니다.

## 연습

`withdrawal.avo`에 출금 한도를 추가하세요. 한도를 넘는 입력을 새 오류 변형으로 반환하고, 출금 실패 후 잔액이 유지되며 `defer`의 두 이벤트가 순서대로 기록됨을 검증하세요.
