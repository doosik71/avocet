# 10. 진단과 네이티브 빌드

[이전 장](09-modules-and-packages.md) · [목차](README.md)

## 오류 위치와 수정 제안 읽기

02장의 숫자 변환과 같은 타입 오류를 만들고 두 가지 출력 형식으로 확인합니다. 아래 코드를 `diagnostic.avo`로 저장하세요.

```avocet
fn scale(points: i64) -> f64 {
    let factor: f64 = points
    return factor * 0.5
}

test "scale converts points" {
    assert scale(6) == 3.0
}
```

```sh
avocet check diagnostic.avo
avocet check diagnostic.avo --error-format=ai-json
```

두 명령 모두 `E4001`을 보고합니다. 사람이 읽는 출력에서는 `points`가 있는 대입 위치를 확인할 수 있습니다. AI-JSON에서는 `diagnostics` 배열의 `code`, `message`, `spans`로 코드와 위치를 찾고, `patches`가 있으면 변경 대상과 제안을 확인합니다. 패치의 `safe_auto_apply`는 자동 적용 가능 여부를 나타냅니다. [AI-JSON과 MCP 설계](../rfcs/0002-ai-json-and-mcp.md)

`E4017`은 현재 네이티브 실행 경로가 지원하지 않는 연산을 가리킵니다. 예를 들어 맵 순회는 해당 `for` 문을 표시합니다. 순서를 정한 키 리스트와 맵 조회를 사용할 수 있는 경우를 AI-JSON의 `hint`로 안내합니다. 이런 제안은 원래 프로그램의 동작을 검토해야 하므로 자동 적용할 편집을 포함하지 않습니다.

`let factor: f64 = f64(points)`로 고친 뒤 포맷과 테스트를 검증합니다. `fmt`는 파일을 수정하고 `fmt --check`는 정규 포맷인지 검사합니다.

```sh
avocet fmt diagnostic.avo
avocet fmt --check diagnostic.avo
avocet check diagnostic.avo
avocet test diagnostic.avo
```

## 디버그와 Release 실행 비교하기

01장의 `hello.avo`를 사용합니다. 기본 빌드는 Cranelift AOT로 네이티브 실행 파일을 만듭니다. `--release`는 CLI의 `mlir` 기능을 사용해 CPU용 최적화 경로를 선택합니다. 01장의 기본 Cargo 빌드에서는 이 기능이 활성화됩니다.

PowerShell에서 실행합니다.

```powershell
avocet build hello.avo -o hello-debug.exe
avocet build hello.avo --release --emit-llvm-ir hello.ll -o hello-release.exe
./hello-debug.exe
./hello-release.exe
```

POSIX 셸에서 실행합니다.

```sh
avocet build hello.avo -o hello-debug
avocet build hello.avo --release --emit-llvm-ir hello.ll -o hello-release
./hello-debug
./hello-release
```

두 실행 파일의 표준 출력은 모두 `Hello, Avocet!`입니다. `hello.ll`은 Release 컴파일 과정에서 내보낸 LLVM IR입니다. 컴파일하고 즉시 실행하려면 `avocet run hello.avo` 또는 `avocet run hello.avo --release`를 사용합니다. [백엔드 설계](../rfcs/0003-backend-mlir-llvm.md)

## 에디터와 AI 도구에 연결하기

stdio 연결을 지원하는 LSP 클라이언트에는 `avocet lsp --workspace .`를 서버 실행 명령으로 지정할 수 있습니다. 현재 서버는 진단, 호버, 정의 이동, 자동완성, Quick Fix와 인라인 테스트 CodeLens를 제공합니다. 서버의 작업 디렉터리 기준으로 `.`을 해석하므로 클라이언트에서 작업 디렉터리를 지정하기 어렵다면 절대 경로를 넘기세요.

VS Code와 Cursor에서는 저장소의 확장을 사용해 `.avo` 파일 하이라이팅과 언어 서버 연결을 설정할 수 있습니다. [Avocet 확장 사용 안내](../../tools/vscode-avocet/README.md)

로컬 MCP 클라이언트에는 `avocet mcp --workspace .`를 지정합니다. `avocet_query_symbol`로 사용할 함수의 시그니처와 계약을 조회하고, `avocet_check`로 작성 중인 소스를 검사한 뒤 `avocet_run_tests`로 인라인 테스트를 실행할 수 있습니다. 두 서버는 클라이언트와 메시지를 주고받으며, 터미널에서 직접 실행하면 요청을 기다립니다. 지원 옵션은 `avocet lsp --help`와 `avocet mcp --help`로 확인할 수 있습니다.

### 첫 패키지에서 테스트와 MCP 연결 확인

```sh
avocet pkg init hello-avocet
cd hello-avocet
avocet test
avocet spec
```

시작 테스트 하나가 통과합니다. `avocet spec`은 설치된 CLI에 내장된 압축 명세를 표준 출력에 씁니다. MCP의 `avocet://spec/compact`와 본문이 같으며 오프라인에서 읽을 수 있습니다.

VS Code 또는 Cursor에서 `hello-avocet` 폴더를 열고 **Avocet: Configure MCP Server for VS Code / Cursor**를 실행합니다. 이 명령은 기존 서버 설정과 기존 Avocet 항목을 보존합니다. MCP 클라이언트에서 `avocet_query_symbol`의 검색어로 `answer`를 지정해 시작 함수가 조회되는지 확인합니다. 다른 클라이언트에서는 실행 명령을 `avocet`, 인자를 `mcp --transport stdio --workspace .`로 설정하고 작업 디렉터리를 패키지 루트로 맞춥니다.

에이전트용 프로젝트 지침이 필요하면 `AGENTS.md`에 다음 내용을 넣을 수 있습니다.

```text
언어 명세는 avocet spec 또는 MCP의 avocet://spec/compact에서 읽는다.
수정 후 avocet check --error-format=ai-json과 avocet test를 실행한다.
safe_auto_apply가 true인 편집만 자동 적용하고 적용 후 다시 검사한다.
```

## 연습

수정한 `diagnostic.avo`의 `scale(6)` 결과를 출력하는 `pub fn main()`을 추가하세요. 기본 경로와 Release 경로의 표준 출력이 모두 `3`인지 확인한 뒤, 인라인 테스트도 다시 실행하세요.
