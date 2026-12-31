# Contributing

```sh
make check          # format, lint, tests, example configurations
make chaos          # fault injection against a local mock
```

Tests need `openssl`, and `bwrap` for sandbox tests. The Redis test is skipped, with a message, unless `SLUICE_TEST_REDIS_URL` names a **disposable** Redis:

```sh
docker run -d --rm --name sluice-test-redis -p 127.0.0.1:56999:6379 redis:7.4-alpine
SLUICE_TEST_REDIS_URL=redis://127.0.0.1:56999/0 cargo test --workspace
docker stop sluice-test-redis
```

- A change to budgets, retries, cancellation, or isolation needs a test that fails without it.
- Tests never contact real providers.
- Never log prompts, responses, or credentials.
- Regenerate `docs/configuration.md` and the Grafana dashboards with their scripts.
- Record user-visible changes in `CHANGELOG.md`.

Contributions are accepted under Apache-2.0.
