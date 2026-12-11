# Avocet 설치 가이드

이 문서는 `v0.1.0-beta.4`의 소스 빌드와 배포 아카이브 설치 방법을 설명합니다. Windows에서는 빌드한 폴더에서 바로 사용하거나, 관리자 권한으로 Program Files 아래의 `Avocet` 폴더에 설치할 수 있습니다.

## Windows에서 소스 빌드

안정판 Rust와 Cargo를 준비합니다. Windows MSVC 툴체인에는 Visual Studio Build Tools의 **C++를 사용한 데스크톱 개발** 워크로드와 Windows SDK가 필요합니다.

PowerShell에서 Avocet 저장소의 루트 `Cargo.toml`이 있는 폴더로 이동한 뒤 실행하세요.

```powershell
rustc --version
cargo --version
cargo build --locked --release -p avocet-cli -p avocet-rt
if ($LASTEXITCODE -ne 0) { throw "Avocet 빌드에 실패했습니다." }
.\target\release\avocet.exe --version
```

기본 Cargo 설정에서는 `target\release`에 다음 파일이 생성됩니다.

| 파일                | 용도                                                                                       |
| ------------------- | ------------------------------------------------------------------------------------------ |
| `avocet.exe`        | Avocet CLI                                                                                 |
| `libavocet_rt.rlib` | `avocet build`와 `avocet run`이 Windows에서 네이티브 실행 파일을 링크할 때 사용하는 런타임 |
| `deps\*.rlib`       | 런타임을 링크할 때 함께 사용하는 의존성 라이브러리                                         |

`cargo build --release`는 **Avocet 컴파일러 자체**를 최적화해 빌드합니다. `avocet build --release`는 **Avocet 소스 프로그램**을 최적화해 빌드합니다. 기본 Cargo 빌드는 소스 프로그램의 Release 빌드에 필요한 `mlir` 기능을 활성화합니다.

## Windows에서 PATH 설정

### 현재 터미널에서 사용

저장소 루트에서 빌드 폴더를 현재 PowerShell의 PATH 앞에 추가합니다.

```powershell
$avocetBinDir = (Resolve-Path .\target\release).Path
$env:Path = "$avocetBinDir;$env:Path"
avocet --version
```

새 터미널에서도 같은 빌드 폴더를 사용하려면 현재 PowerShell에서 `$avocetBinDir`을 실행해 절대 경로를 확인하고, 그 경로를 Windows의 **환경 변수 → 사용자 변수 → Path**에 추가합니다.

### 모든 사용자용으로 설치

배포 ZIP을 내려받거나 저장소 루트에서 Python 3.12 이상으로 `python tools/package-release.py x86_64-pc-windows-msvc --smoke`를 실행해 ZIP을 생성합니다. 압축을 푼 뒤 **관리자 PowerShell**에서 압축을 푼 폴더 안으로 이동합니다.

```powershell
$avocetInstallDir = Join-Path $env:ProgramFiles 'Avocet'

New-Item -ItemType Directory -Force -Path $avocetInstallDir -ErrorAction Stop | Out-Null
Copy-Item -LiteralPath @('.\avocet.exe', '.\avocet-runtime') -Destination $avocetInstallDir -Recurse -Force -ErrorAction Stop

& (Join-Path $avocetInstallDir 'avocet.exe') --version
```

관리자 PowerShell에서 `$avocetInstallDir`을 실행해 설치 디렉터리의 절대 경로를 확인하고, 그 경로를 Windows의 **환경 변수 → 시스템 변수 → Path**에 추가하세요. 새 PowerShell에서 `Get-Command avocet`을 실행하면 실제로 선택된 실행 파일의 경로를 확인할 수 있습니다. 관리자 권한 없이 별도 폴더에 설치하려면 위 명령의 설치 경로를 `Join-Path $env:LOCALAPPDATA 'Avocet'`으로 바꾸고, 그 경로를 사용자 Path에 추가하세요.

Windows에서 Avocet 소스를 네이티브 실행 파일로 만드는 계정에는 PATH에서 접근할 수 있는 `rustc`와 MSVC 링커 및 SDK가 필요합니다. `avocet-runtime\rustc-version.txt`의 Rust 컴파일러와 일치하는 툴체인을 사용하세요. 런타임을 별도 위치에 보관하려면 `AVOCET_RT_DIR`에 해당 디렉터리의 절대 경로를 지정합니다. 설치를 업데이트할 때는 같은 빌드에서 나온 CLI와 런타임을 함께 교체합니다.

## Linux 및 macOS에서 소스 빌드

안정판 Rust와 Cargo, 호스트의 C 컴파일러와 링커를 준비합니다. macOS에서는 Xcode Command Line Tools가 해당 도구를 제공합니다. 저장소 루트에서 실행하세요.

```sh
cargo build --locked --release -p avocet-cli -p avocet-rt
export PATH="$PWD/target/release:$PATH"
avocet --version
```

이 PATH 설정은 현재 셸에 적용됩니다. 새 셸에서도 사용하려면 셸 시작 파일에 `target/release`의 절대 경로를 PATH에 추가합니다. 네이티브 링크에는 같은 빌드의 정적 런타임 `libavocet_rt.a`와 호스트 C 링커가 필요합니다.

## 배포 아카이브 사용

호스트 타깃에 맞는 아카이브와 SHA-256 체크섬을 내려받습니다. Windows x64 파일명은 `avocet-v0.1.0-beta.4-x86_64-pc-windows-msvc.zip`입니다. 압축을 풀고 실행 파일이 있는 디렉터리를 PATH에 추가합니다. `avocet-runtime` 폴더를 실행 파일 옆에 두면 `build`와 `run`에서 패키지에 포함된 런타임과 의존성을 사용합니다. [릴리스 패키징 설정](../.github/workflows/release.yml)

## VS Code 및 Cursor 확장 설치

이미 `avocet`을 설치했다면 같은 실행 파일을 확장과 함께 사용할 수 있습니다. 새 터미널에서 `avocet --version`과 `avocet lsp --help`를 실행해 CLI를 확인하세요. VS Code는 1.90 이상이 필요합니다.

### VSIX 파일 준비

릴리스에 `avocet-language-support-v0.1.0-beta.4.vsix`가 첨부되어 있으면 내려받아 사용하세요. 직접 패키징할 때는 Node.js를 준비하고 저장소 루트에서 다음 명령을 실행합니다. 아래 예시는 `dist/avocet-language-support.vsix`를 생성합니다.

```sh
node tools/vscode-avocet/package-vsix.mjs dist/avocet-language-support.vsix
```

### 확장 설치

VS Code 또는 Cursor의 **확장** 보기에서 **… → Install from VSIX…**를 선택하고 준비한 파일을 엽니다. 설치가 끝나면 **Avocet (.avo) Language Support**가 설치된 확장 목록에 표시됩니다. [VS Code의 VSIX 설치 안내](https://code.visualstudio.com/docs/configure/extensions/extension-marketplace#_install-from-a-vsix) · [Cursor의 VSIX 설치 안내](https://forum.cursor.com/t/cursor-ide-marketplace-extensions/144061/2)

VS Code에서는 저장소 루트에서 다음 명령으로 위에서 만든 확장을 설치하고 버전을 확인할 수도 있습니다. 내려받은 파일을 사용할 때는 설치 명령에 그 파일의 경로를 넘기세요.

```sh
code --install-extension ./dist/avocet-language-support.vsix
code --list-extensions --show-versions
```

### 설치된 Avocet에 연결

확장은 기본적으로 에디터의 PATH에서 `avocet`을 찾습니다. CLI 설치 후 PATH를 바꿨다면 에디터를 완전히 종료한 뒤 다시 실행하세요. 그래도 언어 서버가 시작되지 않으면 에디터 설정에서 `avocet.binaryPath`를 검색하고 실행 파일의 절대 경로를 입력하세요. Windows에서는 `(Get-Command avocet -CommandType Application).Source`로 현재 PowerShell이 사용하는 경로를 확인할 수 있습니다.

저장소 폴더를 에디터에서 열고 `docs/examples/tutorials/hello.avo`를 여세요. 상태 표시줄의 언어 모드가 **Avocet**인지 확인한 다음, 명령 팔레트에서 **Avocet: Run All Tests in Active File**을 실행하세요. 테스트 1개가 통과해야 합니다. 언어 서버 연결 오류는 **출력 → Avocet**에서 확인할 수 있습니다. [확장 기능 안내](../tools/vscode-avocet/README.md)

## 설치 확인

Windows에서는 새 PowerShell에서 저장소 루트로 이동한 뒤 실행합니다. Linux나 macOS에서는 경로 구분자로 `/`를 사용하세요.

```powershell
Get-Command avocet
avocet --version
avocet check .\docs\examples\tutorials\hello.avo
avocet test .\docs\examples\tutorials\hello.avo
avocet run .\docs\examples\tutorials\hello.avo
```

버전이 출력되고, 정적 검사를 통과하고, 인라인 테스트 1개가 성공해야 합니다. `run`의 출력은 `Hello, Avocet!`입니다. 별도 실행 파일 생성까지 확인하려면 Windows에서 다음과 같이 실행하세요.

```powershell
avocet build --release .\docs\examples\tutorials\hello.avo -o .\hello.exe
.\hello.exe
```

## 문제 해결

| 증상                             | 확인할 항목                                                                                                                                                                                                   |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `avocet` 명령을 찾을 수 없음     | 새 터미널에서 `Get-Command avocet -All`을 실행하고 PATH에 실행 파일이 **들어 있는 폴더**가 등록됐는지 확인합니다.                                                                                             |
| 이전 버전이 실행됨               | `Get-Command avocet -All`에서 설치 경로와 기존 빌드 폴더의 순서를 확인합니다.                                                                                                                                 |
| `avocet-rt`를 찾을 수 없음       | CLI와 런타임을 함께 빌드했는지 확인합니다. Windows에서는 `libavocet_rt.rlib`를 CLI 옆에 두거나 `AVOCET_RT_DIR`을 설정합니다.                                                                                  |
| `rustc` 호출 또는 MSVC 링크 실패 | `rustc --version`으로 PATH를 확인하고, Visual Studio Build Tools의 C++ 워크로드와 Windows SDK 설치를 확인합니다. 런타임과 링크에 쓰는 `rustc`의 버전이 다르면 현재 툴체인으로 CLI와 런타임을 다시 빌드하세요. |

[첫 프로그램 튜토리얼](tutorials/01-getting-started.md) · [Avocet 예제 모음](examples/README.md)
