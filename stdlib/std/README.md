# `stdlib/std`

Avocet 표준 라이브러리 루트 네임스페이스(`std.*`) 소스 코드가 위치하는 디렉터리입니다. 모듈별 설계 목록은 상위 [`stdlib/README.md`](../README.md)를 참고하세요.

네이티브 `std.fs`의 `read_text_async(path)`와 `write_text_async(path, text)`는 워커 풀에서 UTF-8 파일을 읽고 씁니다. `await`로 결과를 받고, 읽기는 `Result<str, str>`, 쓰기는 `Result<(), str>`를 반환합니다.
