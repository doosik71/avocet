# Python / Rust → Avocet 변환기

타입이 명시된 Python·Rust 스칼라 함수를 Avocet `.avo`로 변환합니다. 원본 파일에서 지원하는 독립 함수를 추출해 입력할 수 있습니다. 변환에는 Python 표준 `ast`, Rust `syn`, 기존 `avocet fmt`를 사용합니다. 변환 명령은 입력 소스를 실행하지 않습니다.

## 변환

저장소 루트에서 Python 3.10 이상과 Rust 워크스페이스 도구체인을 사용합니다.

```sh
cargo build --locked -p avocet-cli -p avocet-rust-source
python3 tools/transpile/transpile.py input.py -o output.avo
python3 tools/transpile/transpile.py input.rs -o output.avo
target/debug/avocet check output.avo
```

`-o`를 생략하면 표준 출력에 씁니다. 다른 위치에 빌드한 바이너리는 `--avocet`과 `--rust-source`로 지정할 수 있습니다. Python 변환에는 Rust 파서 바이너리가 필요 없습니다.

```python
def scale(value: int) -> int:
    assert 0 <= value <= 100
    scaled = value * 2
    assert scaled <= 200
    return scaled
```

```avocet
pub fn scale(value: i64) -> i64
    requires 0 <= value and value <= 100
    ensures result <= 200
{
    let scaled: i64 = value * 2
    return scaled
}
```

- Python `int`·`bool`과 Rust `i64`·`bool`을 받습니다. 불변 지역 바인딩, `if` 분기, 조건식, 조기 반환, Rust의 마지막 식 반환, 비교·논리 연산, 덧셈·뺄셈·곱셈과 단항 부정을 지원합니다. 모든 실행 경로에서 값을 반환해야 합니다.
- 함수 진입부의 `assert` 또는 `assert!`는 `requires`로 옮깁니다. 조기 반환 없이 이름을 반환하는 함수에서 바로 앞의 단언문이 매개변수와 반환값만 참조하면 `ensures`로 옮깁니다. 그 밖의 단언문은 본문에 남깁니다. Avocet 예약어와 특수 이름은 `avo_` 접두어로 이스케이프합니다.
- 변환은 유효한 원본 코드에 대해 정의됩니다. 호출자는 Python의 입력과 중간 정수 값이 부호 있는 64비트 범위에 들어오도록 해야 합니다. Rust 연산도 원본에서 추론된 정수 타입의 범위 안에 있어야 합니다. 함수 호출, 외부 의존성, 반복문, 재할당, 컨테이너 및 나눗셈·나머지는 지원 범위 밖이며 진단과 함께 종료합니다.

## MCP로 검증하는 합성 데이터셋

```sh
python3 -B tools/transpile/dataset.py /tmp/avocet-week67 --count 1024 --seed 67
python3 -B -m unittest discover -s tools/transpile
```

생성기는 8개 함수 계열에서 파라미터가 다른 Python·Rust 원본을 생성합니다. Python 인터프리터와 오버플로 검사가 켜진 `rustc`로 **생성기 자체의 템플릿만** 실행해 경계값과 분기 입력의 기대 결과를 얻습니다. MCP `avocet_check`가 검사한 가상 버퍼를 `avocet_run_tests`가 JIT 실행합니다. 샘플마다 인라인 테스트 한 개가 실행되어야 하며, 그 안에서 모든 기대 결과를 비교합니다. 검증 실패와 중복 Avocet 코드는 생성을 중단시킵니다.

- `avo/*.avo`는 정규 포맷이 적용된 Avocet 소스입니다.
- `pairs.jsonl`에는 샘플 ID, 계열, 원본 언어와 소스, Avocet 소스, 인라인 테스트, 입력 및 기대값이 있습니다.
- `manifest.json`에는 시드, 검사 도구, 언어별 샘플 수, 실행 결과 비교 건수가 기록됩니다.

새 출력 디렉터리를 지정해야 합니다. 모든 배치가 통과한 뒤 결과를 그 위치에 게시합니다. 시드 67로 Python 512개와 Rust 512개, 실행 결과 비교 6,400건을 검증했습니다. 데이터는 여덟 계열의 합성 변형으로 구성되며, 외부 코드 수집 없이 재생성할 수 있습니다.
