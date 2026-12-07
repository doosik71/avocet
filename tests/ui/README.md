# UI 스냅샷 테스트 (`tests/ui`)

컴파일 성공 케이스와 AI-JSON 진단 출력(`--error-format=ai-json`)을 `insta` 스냅샷으로 회귀 검증하는 디렉터리입니다.

## 핵심 규칙 (Diagnostic-First)

- 새로운 문법·정적 분석·계약·FFI 규칙을 추가할 때는 구현보다 먼저 기대되는 AI-JSON 스냅샷 테스트를 이곳에 추가합니다.
- 초기 Week 1~3 핵심 기준 케이스:
  - `bank_ok.avo`: `requires`, `old(...)`, `ensures`, `mut` 제자리 갱신, 인라인 `test` 통과
  - `bank_alias.avo`: `transfer(acc, acc, 300)`에서 `E2041` (`primary` + `conflict` 스팬 및 `.clone()` 패치) 출력
  - `bank_contract.avo`: `withdraw(b, -100)`에서 `E3012` (`safe_auto_apply: true` 가드 패치) 출력
  - 문법 오류(`E1xxx`), 불변 변수 수정(`E2042`), 사후 조건 위반(`E3013`) 케이스
