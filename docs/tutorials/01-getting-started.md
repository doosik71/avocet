# 01. 첫 프로그램

[목차](README.md) · [다음 장](02-values-and-types.md)

작은 프로그램 하나로 컴파일러가 소스를 검사하고, 인라인 테스트를 실행하고, 네이티브 프로그램을 시작하는 과정을 익힙니다.

## 컴파일러 준비

시스템 폴더에 설치하거나 PATH를 영구적으로 설정할 때는 [Avocet 설치 가이드](../installation-guide.md)를 참고하세요.

안정판 Rust와 Cargo를 준비한 뒤 저장소 루트에서 CLI와 네이티브 링크에 사용할 런타임을 빌드합니다. 네이티브 실행 파일을 만들려면 Rust 툴체인이 사용하는 시스템 링커도 필요합니다. Windows의 MSVC 툴체인에서는 Visual Studio C++ 빌드 도구와 Windows SDK를 사용합니다.

```sh
cargo build --locked -p avocet-cli -p avocet-rt
```

이후 장에서는 빌드한 실행 파일을 `avocet`으로 호출합니다. 아래 명령에서 사용하는 셸에 해당하는 방법으로 현재 세션의 PATH에 추가하세요. 반드시 저장소 루트에서 실행하세요.

```powershell
$env:PATH = "$(Join-Path (Get-Location) 'target/debug');$env:PATH"
avocet --version
```

```sh
export PATH="$PWD/target/debug:$PATH"
avocet --version
```

## 시작점과 첫 테스트

실습용 폴더를 만들고 그 안에 `hello.avo`를 저장합니다.

```avocet
fn greeting(name: str) -> str {
    return "Hello, {name}!"
}

pub fn main() {
    print(greeting("Avocet"))
}

test "greeting includes the name" {
    assert greeting("Avocet") == "Hello, Avocet!"
    assert greeting("Mina") == "Hello, Mina!"
}
```

`greeting`은 `str` 인자 하나를 받고 `str`을 반환합니다. 문자열 안의 `{name}`은 인자로 받은 값으로 바뀝니다. `main`은 실행 파일의 시작점이며, `print`가 결과를 한 줄 출력합니다. 블록은 중괄호로 감싸고 문장 끝에서는 줄을 바꿉니다.

```sh
avocet check hello.avo
avocet test hello.avo
avocet run hello.avo
```

| 명령 | 확인할 결과 |
| --- | --- |
| `check` | 오류와 경고가 각각 0건입니다. |
| `test` | `test` 블록 하나를 JIT로 실행합니다. 안에 있는 두 단언을 모두 만족하면 `1 passed`가 표시됩니다. |
| `run` | `main`을 포함한 실행 파일을 빌드해 실행합니다. 표준 출력은 `Hello, Avocet!`입니다. |

네이티브 링크 단계에서 `avocet-rt`를 찾지 못하면 저장소 루트에서 빌드 명령을 다시 실행하고, 필요하면 `AVOCET_RT_DIR`에 `target/debug`의 절대 경로를 지정하세요. 인라인 테스트는 JIT로 실행하므로 네이티브 실행 파일의 링크 오류를 조사하는 동안에도 `check`와 `test`로 소스를 확인할 수 있습니다.

## 연습

`main`의 이름을 `"Mina"`로 바꿔 `run` 결과를 확인하세요. 이어서 두 번째 `assert`의 기대 문자열만 바꿔 `test`를 실행하면 단언 실패 위치가 표시됩니다. 기대값을 복구해 다시 통과시켜 보세요.
