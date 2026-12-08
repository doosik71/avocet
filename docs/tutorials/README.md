# Avocet 튜토리얼

Avocet은 정적 타입을 가진 네이티브 컴파일 언어입니다. 지역 변수의 타입을 추론하고, 함수 계약과 인라인 테스트를 소스에 담을 수 있습니다. 가변 값 의미론(MVS)으로 값의 변경 범위를 드러내고, 컴파일러가 Perceus 참조 카운팅으로 메모리를 관리합니다. 구조화된 진단과 MCP·LSP는 사람과 AI 도구가 같은 타입, 계약, 오류 정보를 바탕으로 작업할 수 있게 합니다.

## 학습 순서

| 장 | 다루는 내용 |
| --- | --- |
| [01. 첫 프로그램](01-getting-started.md) | 컴파일러 준비, `main`, 검사·실행·테스트 |
| [02. 값과 타입](02-values-and-types.md) | 불변·가변 바인딩, 상수, 숫자 변환, 문자열 보간 |
| [03. 함수와 제어 흐름](03-functions-and-control-flow.md) | 매개변수와 반환, `if`, `while`, `for` |
| [04. 컬렉션과 데이터 모델](04-collections-and-data.md) | 리스트·튜플, 구조체와 메서드, 열거형과 `match` |
| [05. 값의 부재와 실패](05-option-and-result.md) | `Option`, `Result`, `?` 전파와 `??` 기본값 |
| [06. 가변 값 의미론](06-mutable-value-semantics.md) | 독립적인 값, `mut` 매개변수, 배타적 접근, Perceus |
| [07. 계약과 자원 정리](07-contracts-and-defer.md) | 사전·사후 조건, 구조체 불변식, `defer`, 출금 실습 |
| [08. 제네릭과 트레이트](08-generics-and-traits.md) | 타입 매개변수, 트레이트 구현과 제약 |
| [09. 모듈과 패키지](09-modules-and-packages.md) | `use`와 `pub`, 로컬 의존성, 잠금 파일 |
| [10. 진단과 네이티브 빌드](10-diagnostics-and-builds.md) | AI-JSON 읽기, 포맷 검사, CPU 빌드, MCP·LSP |

## 실습 방법

01장에서 컴파일러를 준비한 뒤 각 장에 표시된 이름으로 코드 블록을 UTF-8 파일에 저장하세요. 09장의 패키지 실습에는 별도의 디렉터리 구조가 있습니다. 오류를 관찰하는 예제에는 예상 진단과 검사 명령이 적혀 있습니다. 각 장 마지막의 연습 문제에는 결과를 확인할 기준을 함께 제시합니다.

각 장의 코드가 담긴 `.avo` 파일과 09장의 패키지 매니페스트를 바로 사용할 수도 있습니다. [Avocet 예제 모음](../examples/README.md)

## 검증 기준

예제는 `v0.1.0-beta.1` 이후의 컴파일러 커밋 `2e44308`을 기준으로 검증했습니다. 이 시점에 Cranelift JIT·AOT, CPU Release 경로, 패키지 관리, MCP 리소스와 LSP 코어가 들어 있습니다. 이어진 `bae9a0f`에서는 Week 36의 VS Code·Cursor 확장과 AI 코드 수정 벤치마크가 추가됐습니다. [확장 사용 안내](../../tools/vscode-avocet/README.md)

확인한 맵 리터럴, 간접 클로저 호출, `await`와 `task.scope` 예제는 정적 검사를 통과했으며 Cranelift JIT에서 코드 생성에 실패했습니다. `std.arena.Pool<T>`와 리스트·문자열 메서드는 Week 49부터 JIT와 네이티브 빌드에서 실행되며 [예제 09·10](../examples/README.md)에서 확인할 수 있습니다. 이 주제들과 C·Python FFI, WASM, GPU와 HAL은 소스부터 실행까지 검증할 수 있을 때 다음 장으로 추가합니다. 설계와 구현 일정은 [한국어 언어 명세](../spec/avocet-spec.ko.md), [문법 EBNF](../spec/grammar-ebnf.md), [RFC 목록](../rfcs/README.md), [개발 마일스톤](../milestone.md)을 참고하세요.
