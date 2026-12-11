# `std.net`과 `std.http`

네트워크 작업은 네이티브 타깃에서 실행한다. Rust 런타임의 Tokio 작업이 소켓 I/O를 처리하고, Avocet의 `task.scope`와 `task.timeout`은 요청을 병렬로 실행하고 취소를 전달한다. 대기 중인 작업은 30초 제한을 적용받는다. 작업이 취소되면 I/O 대기를 중단하며, 이미 전송된 TCP 바이트는 상대에게 전달됐을 수 있다. 소켓·리스너·서버는 마지막 Avocet 핸들이 해제되면 닫힌다.

## TCP와 TLS

| 함수                                             | 반환값과 동작                                                                                              |
| ------------------------------------------------ | ---------------------------------------------------------------------------------------------------------- |
| `net.connect(address)`                           | `Result<net.Stream, str>`                                                                                  |
| `net.listen(address)`                            | `Result<net.Listener, str>`. `127.0.0.1:0`은 임시 포트를 할당한다.                                         |
| `net.connect_tls(address, server_name, ca_file)` | `Result<net.Stream, str>`. 서버 이름과 인증서 체인을 검증한다.                                             |
| `net.listen_tls(address, cert_file, key_file)`   | `Result<net.Listener, str>`. PEM 인증서 체인과 비공개 키를 읽는다.                                         |
| `net.accept(listener)`                           | `Result<net.Stream, str>`. TLS 리스너는 핸드셰이크를 완료한 소켓을 반환한다.                               |
| `net.address(listener)`                          | `Result<str, str>`. 리스너에 할당된 주소와 포트를 반환한다.                                                |
| `net.read(stream, max_bytes)`                    | `Result<[i64], str>`. 최대 요청 길이까지 읽는다. 스트림이 닫혔거나 읽기 길이가 0이면 빈 리스트를 반환한다. |
| `net.write(stream, bytes)`                       | `Result<(), str>`. 각 원소는 0–255이고, 성공 시 리스트의 모든 바이트를 쓴다.                               |

주소는 `host:port` 형식이다. IPv6 주소는 `[::1]:443`처럼 대괄호로 감싼다. TLS는 x86-64·ARM64 호스트에서 사용할 수 있다. 클라이언트는 기본 공개 루트 인증서를 신뢰하며, `ca_file`로 PEM 루트 인증서를 추가할 수 있다. 빈 경로는 기본 루트만 사용한다.

## HTTP 클라이언트

| 함수                                                                           | 반환값과 동작                                                                       |
| ------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------- |
| `http.get_text(url)`                                                           | `Result<str, str>`. 성공 상태인 2xx에서 UTF-8 본문을 반환한다.                      |
| `http.get_json<T>(url)`                                                        | `Result<T, str>`. 성공 본문을 `std.json`과 같은 타입 및 불변식 규칙으로 디코딩한다. |
| `http.request(method, url, body)`                                              | `Result<(i64, str), str>`. HTTP 상태와 UTF-8 응답 본문을 반환한다.                  |
| `http.request_with_options(method, url, body, ca_file, http2_prior_knowledge)` | `request`의 결과에 PEM 루트 추가 또는 평문 HTTP/2 연결 옵션을 제공한다.             |

절대 `http://` 또는 `https://` URL을 사용한다. 평문 기본 연결은 HTTP/1.1이고, `http2_prior_knowledge=true`로 평문 HTTP/2를 선택한다. HTTPS는 ALPN으로 HTTP/2 또는 HTTP/1.1을 협상한다. 클라이언트는 요청마다 연결하며 리디렉션을 자동으로 따라가지 않는다.

## HTTP 서버

`http.listen(address)`와 `http.listen_tls(address, cert_file, key_file)`는 `Result<http.Server, str>`을 반환한다. 리스너는 양쪽 HTTP 버전을 처리하며 TLS를 사용할 때 ALPN도 제공한다. `http.address(server)`는 실제 리스너 주소를 반환한다. `http.accept(server)`는 다음 `http.Request`를 기다린다. 요청의 메서드, 쿼리를 포함한 경로, UTF-8 본문, 프로토콜은 각각 `http.method`, `http.target`, `http.body`, `http.protocol`로 읽는다.

`http.respond(request, status, body)`는 `Result<(), str>`을 반환한다. 요청 하나에는 200–599 범위의 최종 응답을 한 번 보낼 수 있다. 응답 없이 요청을 해제하면 서버는 503을 반환한다. HTTP 본문과 개별 TCP 읽기·쓰기에는 8 MiB 한도를 적용한다. 현재 HTTP API는 UTF-8 본문을 받아 버퍼링하며, 사용자 지정 헤더와 스트리밍 본문은 제공하지 않는다. WebAssembly에서는 두 모듈을 사용할 수 없다.

[`fetch_dashboard` 예제](../../docs/examples/recipes/13-fetch-dashboard.avo)는 루프백 서버와 `task.scope`를 사용해 두 HTTP 요청을 병렬 실행한다.
