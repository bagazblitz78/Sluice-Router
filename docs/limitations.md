# Limitations

## By design

- No way around provider quotas or terms.
- No switching models after the first token of a stream.
- No parameters that would let an upstream pick a different model or bill extras.
- No semantic cache by default, and no automatic trust in tool descriptions or risk hints.
- No passwords. Access is by API key, OIDC token, or client certificate.

## Not implemented

| Area | Missing |
| --- | --- |
| Client API | `n > 1`, log probabilities, audio and image output, hosted tools, stored Responses conversations, WebSocket and realtime APIs |
| Providers | gRPC, Bedrock and Vertex signing, more than one endpoint per provider |
| Embeddings | Aliases and failover |
| Classification | ONNX or external classifiers; the built-in one uses rules |
| Policy | OPA, YAML, or remotely stored configuration |
| Tools | Per-destination network rules; the older HTTP+SSE transport; MCP resources, prompts, and sampling |
| Storage | PostgreSQL; object-storage archives |
| Budgets | Freezing one tenant through the API (disable the tenant instead); API-managed limits shared across replicas |
| Audit | Direct SIEM integrations; export is a JSON Lines file |

## Know before relying on it

- Classification is rule-based and tuned mainly for English. Use `min_quality` or name a model where a wrong choice matters.
- Quality scores are your judgement; nothing benchmarks models for you.
- Costs are computed from configured prices and provider-reported tokens. Reconcile them with invoices.
- Strict reservations are pessimistic, and image cost relies on `budget.image_token_bound`.
- TLS uses the `ring` library, which lacks post-quantum key exchange.
- The tool sandbox shares the host kernel. It is not a virtual machine.
