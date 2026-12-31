# Next steps

In priority order.

1. **Try one live provider** with a small limit such as `daily_limit = "0.50"`. Run `sluice doctor`, `sluice provider test NAME`, one streaming request, and one tool call, then compare `sluice usage today` with the provider's own figures. Start with 9Router and confirm the shape of its quota errors.
2. **Run the dependency audit**: `cargo install cargo-deny && cargo deny check`.
3. **Soak test** for a day with realistic traffic, watching memory and database size.
4. **Validate the deployment files** you intend to use: `helm template`, `kubectl apply --dry-run=server`, `promtool check rules`.
5. **Test Redis failover** if you will run several replicas.
6. Reduce durable latency. The lever is the disk sync per reservation: try a faster disk, or pre-reserving small blocks of budget.
7. Show alias tags on the dashboard's Routing Rules page (`sluice-coder` shows no constraint). Add browser tests for dashboard controls, and fuzz tests for the stream decoders.
8. Features by demand: see [docs/limitations.md](docs/limitations.md).

## For whoever continues

- Read `ARCHITECTURE.md`, then `crates/sluice-server/src/pipeline.rs`, the centre of the system.
- Two rules must survive any change: reserve before dispatch, and never settle an unknown outcome as free.
- `CONTRIBUTING.md` lists the checks, and how to start a disposable Redis.
- Nothing has been committed to git yet.
