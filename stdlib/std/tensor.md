# `std.tensor`

`Tensor<T>`는 행 우선 순서의 연속 저장소와 형상을 갖는 네이티브 텐서다. 원소 타입은 `f32`, `f64`, `i32`, `i64`를 지원한다. 형상의 원소는 음이 아닌 `i64`이며 빈 형상 `[]`은 원소가 하나인 스칼라를 뜻한다. 생성할 때 형상에 맞는 원소 개수를 검사한다.

```avocet
use std.tensor

pub fn project() -> Result<[f32], str> {
    let matrix = tensor.from_list<f32>([1.0, 2.0, 3.0, 4.0], [2, 2])?
    let vector = tensor.from_list<f32>([5.0, 6.0], [2])?
    let product = matrix.matmul(vector)?
    return product.to_list()
}
```

| API | 동작 |
| --- | --- |
| `tensor.from_list<T>(values, shape)` | 호스트 리스트를 압축해 CPU 텐서를 만든다. |
| `x.shape()` | 형상을 `[i64]`로 반환한다. |
| `x.to_list()` | 형상과 관계없이 평탄한 호스트 리스트를 반환한다. |
| `x.add(y)` | 뒤쪽 축부터 브로드캐스팅하여 원소별로 더한다. |
| `x.matmul(y)` | 벡터, 행렬 또는 배치 행렬을 곱한다. |
| `x.to_cuda(ordinal)`, `x.to_cpu()` | 저장 장치를 명시적으로 선택한다. |
| `x.device_type()`, `x.device_id()` | DLPack 장치 종류(CPU 1, CUDA 2)와 장치 번호를 반환한다. |
| `x.to_dlpack()`, `tensor.from_dlpack<T>(value)` | CPU 또는 CUDA 저장소를 DLPack으로 인계한다. 실패 시 `PyError`를 반환한다. |

데이터를 생성하거나 읽거나 옮기는 네이티브 연산의 실패는 `Result<…, str>`로 돌아온다. 두 텐서를 받는 연산은 같은 원소 타입과 저장 장치를 요구한다. 결과도 그 장치에 저장된다. CPU 텐서의 행렬곱은 CUDA 백엔드에서 계산할 수 있으며, 이 경우에도 결과의 저장 장치는 CPU다. x86-64 CPU의 부동소수점 행렬곱은 AVX를 사용한다. CUDA 행렬곱은 `f32`와 `f64`를 지원하며, 그 외의 경우에는 CPU 경로를 사용한다. 정수 연산은 원소 비트 폭에서 순환한다. WebAssembly에서는 `std.tensor`를 사용할 수 없다.

## 행렬곱 차원 규칙

`matmul`은 왼쪽 벡터에 앞쪽 길이 1인 축을, 오른쪽 벡터에 뒤쪽 길이 1인 축을 임시로 붙인다. 그런 다음 마지막 두 축을 행렬로 해석하고, 곱셈의 안쪽 축 길이가 같은지 확인한다. 선행 배치 축은 뒤쪽부터 맞추고 길이가 같거나 한쪽이 1인 경우에 브로드캐스트한다. 배치마다 원본 행렬의 오프셋을 사용한다. 연산이 끝나면 임시 축을 제거하므로 벡터 내적 결과는 스칼라 텐서다.

| 입력 형상 | 출력 형상 |
| --- | --- |
| `[k] × [k]` | `[]` |
| `[k] × [k, n]` | `[n]` |
| `[m, k] × [k]` | `[m]` |
| `[m, k] × [k, n]` | `[m, n]` |
| `[2, 1, m, k] × [3, k, n]` | `[2, 3, m, n]` |

스칼라 입력, 안쪽 축 불일치, 호환되지 않는 배치 형상은 오류다. 길이 0인 배치 축이나 출력 축은 빈 출력을 만들고, 안쪽 축만 길이 0이면 출력 원소는 모두 0이다.

## DLPack과 커널 퓨전

`py.to_dlpack(list)`는 백엔드 설정과 관계없이 독립된 CPU 저장소를 만든다. GPU 저장이 필요하면 `Tensor.to_cuda(ordinal)`을 호출한다. 텐서의 DLPack 내보내기는 실제 장치와 번호, 형상, 원래 버퍼를 유지한다. 소비자가 버퍼를 소유하므로 내보낸 텐서와 같은 핸들을 가리키는 별칭에서는 이후 데이터 연산이 오류가 된다. 형상과 장치 조회는 계속 사용할 수 있다.

`tensor.from_dlpack<T>`는 일회용 캡슐이나 Python 프로토콜 객체의 연속 행 우선 저장소를 원래 장치에서 인계받는다. 생산자는 인계 전에 접근을 동기화해야 한다. CPU 텐서가 필요하면 `to_cpu()`, 일반 리스트로 값을 읽으려면 `to_list()`를 호출한다. [DLPack Python 명세](https://dmlc.github.io/dlpack/latest/python_spec.html)

텐서를 만들기 전에 연속 `std.par.map`으로 리스트를 가공하면 `--lower-linalg`가 한 번만 사용되는 중간 결과를 융합할 수 있다. 형상과 장치는 `tensor.from_list`에서 정한다. [퓨전 예제](../../tests/tensor/fused.avo) · [행렬곱 회귀 테스트](../../tests/tensor/matmul.avo)
