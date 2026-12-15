# Working on the server edition

Keep the server and migrations in `backend/`. The dashboard and browser dependencies live in `frontend/`. The final image must run without Node.js. Use `rust-port` for historical comparisons. Work on a separate branch. Preserve authorship, the license and benchmark results with instructions for reproducing them.

## Checks from the repository root

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
npm --prefix frontend ci --ignore-scripts --no-audit --no-fund
npm --prefix frontend run build
node --test benchmarks/k6/overnight.test.mjs
docker build -t omniroute:local .
TEST_BROWSER=1 sh tests/container.sh omniroute:local
```

The optional browser check requires Chrome and Node.js 22.22.2. Omit `TEST_BROWSER=1` to run the HTTP, authentication and restore checks alone. Always use disposable secrets and isolated volumes. See the [operations guide](docs/operations.md) and [k6 methodology](benchmarks/k6/README.md).

In a fresh clone, enable hooks with `git config core.hooksPath .husky`. They require Node.js, Cargo and gitleaks. Review the index before committing. Keep databases, backups, private keys and generated builds out of Git. Preserve published history unless the repository owner explicitly requests a rewrite. Update the environment reference and example alongside Compose. Put new repository checks in `scripts/check/`.
