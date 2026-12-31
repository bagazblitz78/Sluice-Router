# Clients

Create a key with `sluice key create --name laptop`. A key created while the gateway runs is accepted within about a second.

Use an alias such as `sluice-auto`, or name a model as `provider/model`. `GET /v1/models` lists both.

## curl

```sh
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $SLUICE_API_KEY" -H "Content-Type: application/json" \
  -d '{"model": "sluice-auto", "stream": true, "messages": [{"role": "user", "content": "Hello"}]}'

curl http://127.0.0.1:8787/v1/messages \
  -H "x-api-key: $SLUICE_API_KEY" -H "anthropic-version: 2023-06-01" -H "Content-Type: application/json" \
  -d '{"model": "sluice-smart", "max_tokens": 200, "messages": [{"role": "user", "content": "Hello"}]}'

curl http://127.0.0.1:8787/v1/embeddings \
  -H "Authorization: Bearer $SLUICE_API_KEY" -H "Content-Type: application/json" \
  -d '{"model": "openai/your-embedding-model", "input": "Hello"}'
```

Embedding models must be named exactly, and need the `embeddings` capability in the configuration.

## OpenAI Python SDK

```python
import os
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8787/v1", api_key=os.environ["SLUICE_API_KEY"], max_retries=0)
reply = client.chat.completions.create(model="sluice-auto", messages=[{"role": "user", "content": "Hello"}])
print(reply.choices[0].message.content)
```

## OpenAI JavaScript SDK

```js
import OpenAI from "openai";
const client = new OpenAI({ baseURL: "http://127.0.0.1:8787/v1", apiKey: process.env.SLUICE_API_KEY, maxRetries: 0 });
const stream = await client.chat.completions.create({ model: "sluice-coder", stream: true, messages: [{ role: "user", content: "Hello" }] });
for await (const part of stream) process.stdout.write(part.choices[0]?.delta?.content ?? "");
```

Sluice already retries and fails over, so turn SDK retries off to avoid multiplying them.

These SDK examples follow the documented API but were not run against the SDKs themselves; OpenCode, which uses `@ai-sdk/openai-compatible`, was.

## Sessions

Send `X-Sluice-Session-ID` to keep a conversation on one model and count it against session budgets.
