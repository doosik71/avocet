# `std.db` 연결 풀과 트랜잭션

`db.sqlite(path, capacity)`와 `db.postgres(dsn, capacity)`는 `Result<db.Pool, str>`을 반환한다. 풀을 열 때 연결 한 개를 확인하고, 필요에 따라 지정한 용량까지 연결을 연다. SQLite의 `:memory:`와 빈 경로에 생기는 임시 DB는 용량 1을 사용한다.

`await pool.acquire()?`로 `db.Connection`을 빌리고 `defer conn.release()`로 반환한다. 풀을 기다리는 태스크는 취소할 수 있으며 기본 대기 한도는 30초다. 이미 시작한 DB 호출은 드라이버가 호출을 마칠 때까지 기다린다.

`await conn.begin()?`은 `db.Transaction`을 반환한다. `tx.commit()`으로 확정하고 `tx.rollback()`으로 취소한다. 활성 트랜잭션을 해제하거나 연결을 반환하면 롤백한다. 정리에 실패한 연결은 폐기한다. PostgreSQL 연결은 반환할 때 `DISCARD ALL`로 세션 상태도 정리한다.

## 행 삽입

```avocet
let tx = await conn.begin()?
let id = await tx.insert("users", {"email": email, "age": age})?
let _ = await tx.commit()?
```

`insert`는 비어 있지 않은 맵 리터럴을 받는다. 키는 문자열 리터럴이고, 값은 문자열, 정수, 부동소수점, 불리언, `str?` 또는 `none`이다. 이름은 ASCII 영문 또는 밑줄로 시작하고 이후에는 ASCII 영문, 숫자, 밑줄을 사용할 수 있다. 테이블명과 컬럼명은 각각 최대 63바이트이며 대소문자만 다른 중복 컬럼은 거부한다. 검증한 이름은 큰따옴표로 인용하고, 값은 모두 바인딩한다. 대상 테이블은 정수형 `id`를 반환해야 한다. API는 `Result<i64, str>`로 반환한다.

## 매개변수 바인딩 SQL

`conn.query(sql, params)`와 `tx.query(sql, params)`는 한 문장과 `[str?]` 매개변수를 받고 `Result<[[str?]], str>`을 반환한다. SQLite의 자리표시자는 `?1`, `?2`이고 PostgreSQL은 `$1`, `$2`를 사용한다. 값은 UTF-8 텍스트로 전달하며 `none`은 SQL NULL이 된다. 반환되는 행은 컬럼 순서의 텍스트와 `none`으로 이루어지며, 결과 컬럼이 없는 명령은 빈 리스트를 반환한다. 트랜잭션 경계는 `begin`, `commit`, `rollback`으로 관리한다.

## 네이티브 드라이버

SQLite의 `insert`에는 `RETURNING`을 지원하는 SQLite 3.35 이상이 필요하다. [SQLite 3.35 릴리스 노트](https://www.sqlite.org/releaselog/3_35_0.html)

Windows에서는 기본으로 시스템의 `winsqlite3.dll`을 사용한다. 다른 설치를 사용할 때는 `AVOCET_SQLITE_LIB`에 절대 경로를 지정한다. PostgreSQL은 `libpq`를 사용하며 `AVOCET_POSTGRES_LIB`로 절대 경로를 지정할 수 있다. 두 드라이버는 호출 시 로드한다. WebAssembly에서는 `std.db`를 사용할 수 없다.

[`register_user` 예제](../../docs/examples/recipes/14-register-user.avo)를 SQLite로 실행할 수 있다. PostgreSQL 통합 테스트에는 테스트 DB의 접속 문자열을 `AVOCET_TEST_POSTGRES_URL`로 전달한다.

```text
avocet run docs/examples/recipes/14-register-user.avo
avocet test docs/examples/recipes/14-register-user.avo
avocet test tests/db/postgres.avo
```
