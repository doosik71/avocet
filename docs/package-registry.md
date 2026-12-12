# Local directory registry protocol

The first registry implementation is a local directory. It stores immutable package snapshots and one TOML index record per published version:

```text
registry/
  index/<package>/<version>.toml
  packages/<package>/<version>/Avocet.toml
  packages/<package>/<version>/src/...
```

Each index record uses protocol version 1:

```toml
protocol_version = 1
name = "arithmetic"
version = "0.1.0"
checksum = "sha256:<64 lowercase hex digits>"
package = "../../packages/arithmetic/0.1.0"
```

The checksum is the package manager's deterministic SHA-256 digest of `Avocet.toml` and all `.avo` files, sorted by normalized relative path with CRLF normalized to LF. `avocet pkg add <name> --version <version> --registry <directory>` validates the index identity, package path, manifest identity, and checksum before adding the package as a path dependency. The exact version is recorded in the manifest and lockfile.

Publish with `avocet pkg publish --registry <directory>`. Put the registry outside the package's source tree or in an omitted directory such as `target/registry`. Publishing an existing name and version fails; publish a new version instead. Registry package snapshots omit `.git`, `.avocet`, and `target`, and reject symlinks. This protocol is local-only: it does not define remote transport, authentication, or concurrent writers.
