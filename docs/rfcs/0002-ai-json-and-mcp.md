# RFC-0002: AI-JSON 에러 포맷 및 내장 MCP 서버 인터페이스 명세

- **상태**: Frozen (Phase 1 — `v0.1.0-alpha.2`)
- **관련 크레이트**: `avocet-diag`, `avocet-mcp`, `avocet-cli`

## 개요

기존 컴파일러의 에러 메시지는 사람 눈으로 읽도록 설계되어 있어 AI 에이전트에게는 비효율적입니다. ANSI 색상 코드, 불완전한 줄 번호, 모호한 수정 힌트 때문에 LLM이 원인을 추측하다가 5~6회 이상 수정 루프를 낭비합니다.

Avocet은 컴파일러의 정적 분석 결과(AST·심볼·계약)를 기계가 즉시 적용할 수 있는 패치 형태로 직렬화(`ai-json`)하고, 단일 바이너리에 내장된 MCP 서버(`avocet mcp`)를 통해 디스크 쓰기 없이 밀리초 단위로 검증하는 **2단계 자가 치유 아키텍처**를 채택합니다.

---

## 1. AI-JSON 에러 포맷 명세 (`--error-format=ai-json`)

`avocet check --error-format=ai-json` 실행 시 출력되는 최상위 스키마입니다. 토큰 소모를 줄이기 위해 장황한 설명을 배제하고 원인 코드, 충돌 범위, 관련 심볼 컨텍스트, 기계 적용 가능 패치(Machine-Applicable Patch)만 구조화해 반환합니다.

### 1.1. 핵심 필드 구조

| 필드 | 타입 | 역할 |
| :--- | :--- | :--- |
| `schema_version` | `string` | 에이전트 파서 호환성 버전 (예: `"1.0"`) |
| `summary` | `object` | 전체 에러/경고 개수 및 자동 수정 가능 건수 |
| `diagnostics[].code` | `string` | 고유 에러 코드 (`E1xxx` 문법, `E2xxx` 메모리/Aliasing, `E3xxx` 계약, `E4xxx` 타입, `E5xxx` GPU/병렬, `E6xxx` FFI, `W9xxx` 가드레일) |
| `diagnostics[].category` | `string` | 에러 분류 (`aliasing_violation`, `contract_unmet`, `type_mismatch` 등) |
| `diagnostics[].spans` | `array` | 오류 발생 위치(`primary`)와 연관 위치(`conflict`, 선언부 등)의 바이트·행·열 오프셋 |
| `diagnostics[].context_symbols` | `array` | 오류 해결에 필요한 외부 함수 시그니처·계약·타입 정의 (AI의 추측 차단) |
| `diagnostics[].patches` | `array` | AST 기반으로 생성된 수정 후보 목록 (`confidence`와 `safe_auto_apply` 포함) |

### 1.2. 예시 A: 배타적 가변 접근(Aliasing) 위반 (`E2041`)

동일한 변수 `acc`를 두 개의 `mut` 인자로 동시 전달했을 때의 출력입니다.

```json
{
  "schema_version": "1.0",
  "status": "error",
  "summary": { "errors": 1, "warnings": 0, "auto_fixable": 1 },
  "diagnostics": [
    {
      "id": "diag_01",
      "code": "E2041",
      "severity": "error",
      "category": "aliasing_violation",
      "message": "Variable 'acc' is passed as 'mut' more than once in the same call.",
      "spans": [
        {
          "role": "primary",
          "file": "src/bank.avo",
          "line": 14,
          "col_start": 16,
          "col_end": 19,
          "snippet": "transfer(acc, acc, 500)",
          "label": "second mutable access to 'acc'"
        },
        {
          "role": "conflict",
          "file": "src/bank.avo",
          "line": 14,
          "col_start": 11,
          "col_end": 14,
          "label": "first mutable access to 'acc' occurs here"
        }
      ],
      "context_symbols": [
        {
          "name": "transfer",
          "signature": "fn transfer(from: mut Account, to: mut Account, amount: u64) -> Result<Receipt, TxError>",
          "contracts": [
            "requires amount > 0",
            "requires from.balance >= amount"
          ]
        }
      ],
      "patches": [
        {
          "patch_id": "p1",
          "title": "자기 이체 방지 가드 추가 또는 별도 대상 변수 지정",
          "strategy": "semantic_review",
          "confidence": 0.45,
          "safe_auto_apply": false,
          "hint": "Passing the same Account as both 'from' and 'to' is likely a logic bug. Check if 'to' should be a different variable."
        },
        {
          "patch_id": "p2",
          "title": "두 번째 인자를 독립 복사본으로 분리",
          "strategy": "clone_value",
          "confidence": 0.85,
          "safe_auto_apply": false,
          "edits": [
            {
              "file": "src/bank.avo",
              "line_start": 14,
              "col_start": 16,
              "line_end": 14,
              "col_end": 19,
              "replacement": "acc.clone()"
            }
          ]
        }
      ]
    }
  ]
}
```

### 1.3. 예시 B: 계약(Contract) 사전 조건 미충족 (`E3012`)

`withdraw` 함수의 `requires amount > 0` 조건을 검증하지 않고 외부 입력값을 넘겼을 때, 컴파일러가 `safe_auto_apply: true` 가드 패치를 즉시 제안합니다.

```json
{
  "schema_version": "1.0",
  "status": "error",
  "summary": { "errors": 1, "warnings": 0, "auto_fixable": 1 },
  "diagnostics": [
    {
      "id": "diag_02",
      "code": "E3012",
      "severity": "error",
      "category": "contract_unmet",
      "message": "Cannot prove precondition 'amount > 0' for call to 'withdraw'.",
      "spans": [
        {
          "role": "primary",
          "file": "src/api.avo",
          "line": 28,
          "col_start": 3,
          "col_end": 28,
          "snippet": "withdraw(user.balance, req.amt)"
        }
      ],
      "context_symbols": [
        {
          "name": "withdraw",
          "signature": "pub fn withdraw(balance: mut i64, amount: i64) -> i64",
          "contracts": ["requires amount > 0", "requires balance >= amount"]
        }
      ],
      "patches": [
        {
          "patch_id": "p1",
          "title": "호출 전 사전 조건 검증 가드 삽입",
          "strategy": "insert_guard",
          "confidence": 0.96,
          "safe_auto_apply": true,
          "edits": [
            {
              "file": "src/api.avo",
              "line_start": 28,
              "col_start": 1,
              "line_end": 28,
              "col_end": 1,
              "replacement": "  if req.amt <= 0 { return Err(ApiError.InvalidAmount) }\n"
            }
          ]
        }
      ]
    }
  ]
}
```

---

## 2. 내장 MCP 서버 인터페이스 명세 (`avocet mcp`)

Avocet 단일 CLI에 내장된 MCP 서버는 **stdio**(로컬 IDE·CLI 에이전트용) 및 **Streamable HTTP**(원격 에이전트용) 전송을 지원합니다. 컴파일러의 메모리 내 증분 AST 캐시(`salsa` 기반)를 직접 공유하므로, 모든 도구 응답이 **10ms 미만**으로 완료됩니다.

### 2.1. MCP Tools (에이전트 실행 도구)

| 도구명 | 주요 목적 | 핵심 입력 파라미터 | 반환값 |
| :--- | :--- | :--- | :--- |
| `avocet_check` | 디스크 저장 없이 가상 버퍼의 타입·Aliasing·계약 검사 | `files: [{path, content}]`, `include_patches: bool` | AI-JSON 진단 결과 |
| `avocet_apply_patch` | 컴파일러가 제안한 `patch_id`를 적용하고 즉시 재검증 | `file`, `patch_id`, `run_tests: bool` | 수정된 diff + 재검증 결과 |
| `avocet_query_symbol` | 특정 모듈·타입·함수(및 C/Python FFI 심볼)의 정확한 시그니처와 계약 조회 | `query` (예: `"std.http.get_json"`, `"c:sqlite3.h:sqlite3_open"`), `depth` | 시그니처, 계약, 불변식, 짧은 용례 |
| `avocet_run_tests` | 변경된 함수와 연관된 인라인 `test` 블록만 선별 실행 | `target_files: [string]`, `filter: string?` | 통과/실패 목록 + 실패한 `assert` 값 |
| `avocet_slice_context` | 특정 함수를 수정하는 데 필요한 최소 의존성 코드만 추출 | `file`, `symbol_name`, `max_tokens: int` | 압축된 시그니처 및 호출 그래프 |
| `avocet_profile_hal` | HAL 실행 트레이스를 분석해 GPU/CPU 라우팅 병목 진단 및 패치 제안 | `trace_log` / `target_file` | 병목 원인 + AI-JSON 수정 패치 |

### 2.2. 핵심 도구 JSON 입출력 계약 (`avocet_check`)

```json
{
  "name": "avocet_check",
  "arguments": {
    "files": [
      {
        "path": "src/bank.avo",
        "content": "fn main() { let mut a = Account.mock(100)\n  transfer(a, a, 50) }"
      }
    ],
    "include_patches": true
  }
}
```

- **핵심 이점**: 에이전트가 파일을 디스크에 덮어쓰고 셸 명령을 실행하는 과정이 생략됩니다. 가상 메모리 버퍼에서 검증이 통과된 코드만 최종 반영하므로 작업 디렉터리가 깨진 코드로 오염되지 않습니다.

### 2.3. MCP Resources (읽기 전용 컨텍스트 리소스)

| 리소스 URI | 설명 | 활용 시점 |
| :--- | :--- | :--- |
| `avocet://spec/compact` | Avocet 전체 문법·연산자·표준 패턴을 8K 토큰 이내로 압축한 명세 (`docs/spec/avocet-spec.md`) | 세션 시작 시 프롬프트 캐싱 주입 |
| `avocet://project/api-index` | 현재 프로젝트의 모든 `pub` 구조체·함수·계약 인덱스 | 파일 탐색 대신 한 번에 구조 파악 |
| `avocet://diagnostics/live` | 워크스페이스 전체의 실시간 컴파일 오류 스트림 | 백그라운드 모니터링 및 일괄 수정 |

---

## 3. 1~2회 루프 자가 치유 실행 흐름 및 가드레일

### 표준 시퀀스

1. **사전 조회 (Hallucination 차단)**: 코드를 쓰기 전 `avocet_query_symbol`로 사용할 라이브러리 함수의 정확한 시그니처와 `requires` 계약을 확인합니다.
2. **가상 검증 (`avocet_check`)**: 생성한 코드를 디스크에 쓰기 전 `avocet_check`에 전달해 문법·타입·Aliasing·계약 위반을 10ms 내에 검사합니다.
3. **1차 자동 치유 (Deterministic Patch)**: 반환된 AI-JSON에 `safe_auto_apply: true` 패치가 있으면 LLM이 코드를 다시 생성하지 않고 `avocet_apply_patch`로 AST 패치를 즉시 적용합니다.
4. **2차 의미 치유 (Semantic Fix)**: `E2041`(Aliasing 위반)처럼 로직 판단이 필요한 경우, AI는 `context_symbols`와 `conflict` 스팬 정보만 보고 1회 재생성한 뒤 `avocet_check`로 재검증합니다.
5. **계약·테스트 최종 확인 (`avocet_run_tests`)**: 컴파일을 통과하면 해당 파일의 인라인 `test` 블록을 실행해 런타임 동작과 `ensures` 사후 조건까지 검증한 뒤 디스크에 최종 저장합니다.

### 무한 루프 방지 가드레일

- **동일 에러 코드 반복 감지**: 동일한 `(file, code, line)` 오류가 2회 연속 발생하면, `avocet_check` 응답에 `"escalation_recommended": true` 플래그를 포함해 에이전트가 추측을 멈추고 사람에게 구조화된 선택지(Diff + 원인 요약)를 묻도록 유도합니다.
- **계약 약화 금지 규칙 (`W9001: contract_weakened`)**: AI가 에러를 억지로 통과시키기 위해 기존 `requires`/`ensures`/`invariant` 조건을 삭제하거나 완화하려 할 경우, MCP 서버가 `W9001` 경고를 발생시켜 사용자의 명시적 승인을 요구합니다.
