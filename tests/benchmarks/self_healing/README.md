# LLM 자가 치유 벤치마크 (Week 68)

CLI, 웹 API, 그래프, C FFI, GPU 병렬 커널에서 함수 단위 수리 과제를 각각 20개씩 실행합니다. 과제에는 요구사항, 결함이 있는 Avocet 소스, 공개 입력 예시가 포함됩니다. 컴파일 오류뿐 아니라 컴파일을 통과하는 동작 오류도 포함합니다. 웹 API는 라우팅·상태 코드·JSON 처리 로직을, GPU 병렬 과제는 `std.par` 커널을 CPU 폴백에서 검증합니다.

## 실행과 재생

Linux x86-64에서 Python 3.10 이상과 사용자 네임스페이스를 사용할 수 있는 Bubblewrap이 필요합니다. 실시간 실행에는 선택한 모델이 설치된 Ollama 서버도 필요합니다. 모델이 수정한 코드는 작업공간 및 외부 네트워크와 분리된 MCP 프로세스에서 실행합니다.

```sh
cargo build --locked -p avocet-cli
python3 -B tests/benchmarks/self_healing/bench.py audit --jobs 4
python3 -B tests/benchmarks/self_healing/bench.py live \
  --model qwen3.5:latest --thinking retry --reasoning-tokens 2048 --jobs 2 --seconds 110 \
  --record /tmp/avocet-week68-live.jsonl
python3 -B tests/benchmarks/self_healing/bench.py replay \
  --record tests/benchmarks/self_healing/week68-model-run.jsonl --jobs 4
python3 -B -m unittest discover -s tests/benchmarks/self_healing
```

Ollama의 기본 주소는 `http://127.0.0.1:11434`입니다. `--endpoint`로 바꿀 수 있습니다. `--only`는 쉼표로 구분한 과제 ID를 받으며, `--seconds`는 과제당 실시간 예산을 지정합니다. `--thinking retry`는 두 번째 응답부터 모델의 추론 모드를 사용합니다. 전체 100과제 실행에서 2회 이내 성공률이 90% 미만이면 종료 코드 2를 반환합니다.

후속 응답 설정만 비교할 때는 `--reuse-first <recording>`을 사용할 수 있습니다. `--reuse-matching <recording>`은 과제별로 요청이 바뀌는 첫 지점까지 기록을 재사용합니다. 두 방식 모두 모델 다이제스트와 재사용할 요청 해시를 확인합니다. `--reasoning-tokens`로 추론 모드의 출력 예산을 조정할 수 있습니다.

## 채점

- `audit`는 모든 기준 구현이 통과하고 해당 결함 입력이 실패하는지 확인합니다.
- `live`는 최신 MCP `avocet_check` 진단과 패치 적용 후 줄을 모델에 전달합니다. 모델 응답 한 번이 수정 1회입니다. 모델이 패치 ID를 선택하면 `avocet_apply_patch`를 호출하고, 텍스트 편집을 선택하면 지정한 줄 범위를 교체합니다.
- 초기 실행에서 입력 하나로 실패를 재현할 수 있으면 그 예시를 공개합니다. 검사와 계약 가드레일을 통과한 후보는 별도의 MCP 세션에서 `avocet_run_tests`로 채점합니다. 기준 구현과 전체 채점 테스트는 채점 단계에서만 사용합니다. 미수정 상태가 반복되거나 모델이 중단하거나 시간 예산이 끝나면 그 과제를 종료합니다. 2회보다 늦게 성공한 과제도 별도로 집계합니다.
- `replay`는 모델 호출 없이 기록된 응답을 다시 적용해 MCP 검사와 실행 테스트를 반복합니다. 과제 데이터, 시스템 프롬프트, 각 모델 요청의 해시와 최종 소스를 대조합니다.

[Week 68 측정 보고서](../ai_self_healing_week68_report.md)
