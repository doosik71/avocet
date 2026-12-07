# Phase 0 검증용 Python 프로토타입 (`tools/proto-py`)

Rust 컴파일러 본체 구현에 앞서 Avocet의 핵심 문법, 정적 Aliasing·불변성 검사, 계약 검증 및 AI-JSON 진단 포맷을 빠르게 검증하고 회귀 비교 기준으로 삼기 위한 Python 3.10+ 프로토타입(`avocet_proto.py`) 디렉터리입니다.

## `avocet_proto.py` 구성 (표준 라이브러리 전용, 외부 의존성 없음)

1. **Span & AI-JSON Diagnostic Reporter**: `Span`, `Diagnostic`, `AvocetError`, `format_ai_json()` (`--error-format=ai-json` 스키마 v1.0)
2. **Lexer**: 키워드(`pub`, `fn`, `let`, `mut`, `return`, `requires`, `ensures`, `test`, `assert`, `if`, `else`, `and`, `or`, `not`, `old`, `true`, `false`), 숫자 밑줄(`10_000`), 연산자 및 금지 연산자(`E1001`, `E1002`) 감지
3. **AST Definitions**: `Param`, `FnDecl`, `TestDecl`, `LetStmt`, `AssignStmt`, `ReturnStmt`, `AssertStmt`, `IfStmt`, `ExprStmt`, `BinOp`, `UnaryOp`, `CallExpr`, `OldExpr`, `VarExpr`, `Literal`
4. **Recursive Descent Parser**: 최상위 `fn`/`test`, 계약 절 원문 추출, 우선순위 기반 표현식 파싱 (`E1003`~`E1005`)
5. **Static Analyzer**:
   - `E2041 (aliasing_violation)`: 동일 변수를 한 호출의 복수 `mut` 인자로 전달 시 `primary` + `conflict` 스팬 및 `.clone()` 패치 생성
   - `E2042 (mutability_violation)`: 불변 변수 재할당 또는 `mut` 매개변수 전달 시 `let mut` 자동 수정 패치 생성
6. **Runtime Interpreter**: 값 의미론(`copy.deepcopy`) + `mut` 제자리 쓰기(`Cell`), `requires` 사전 조건 검사(`E3012` + `safe_auto_apply: true` 가드 패치), `old(...)` 스냅샷, `ensures` 사후 조건 검사(`E3013`), 인라인 `test` 및 `assert` 검사(`E3099`)
7. **3가지 라이브 검증 시나리오**:
   - **Demo 1 (`bank_ok.avo`)**: `requires`, `old(balance)`, `mut` 제자리 갱신, `ensures`, `assert` 모두 통과
   - **Demo 2 (`bank_alias.avo`)**: `transfer(acc, acc, 300)` 실행 전 정적 단계에서 `E2041` AI-JSON 출력
   - **Demo 3 (`bank_contract.avo`)**: `withdraw(b, -100)` 호출 시 `E3012` AI-JSON 및 자동 가드 패치 출력

## 실행 방법 (구현 배치 후)

```bash
python3 tools/proto-py/avocet_proto.py
```
