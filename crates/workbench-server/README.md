# Headless workbench

```sh
cargo run --locked -p workbench-server -- --project ./local.db --create \
  --listen 127.0.0.1:8080 --api 127.0.0.1:8090
```

Omit `--create` to reopen a project. Only one process can own the project at a time. Repeat `--listen` for several proxies. Without it, the server starts saved listeners with `auto_start: true`. A new project has none. Port zero requests an available port. Stderr reports actual addresses and the token file path. SIGINT and SIGTERM stop admission, drain connections and close the project.

The API defaults to `127.0.0.1:8090`. Use `--token-file PATH` to specify a private text file containing one bearer token. The default is the canonical project filename with `.token` appended. A missing file gets a random 256-bit hex token with owner-only permissions. Existing files must be private regular files (mode 600 on Unix). Keep the file in a trusted directory. Restart after replacing it to rotate credentials.

**The bearer grants full project access**, including original traffic, proxy credentials, client keys in settings, sending requests and managing listeners. Keep it out of model prompts. MCP tool restrictions apply only to MCP and the assistant. Use stdio for clients that should have no REST credential.

Non-loopback API and proxy binds require `--allow-remote`. A saved remote listener also needs `allow_remote: true`. The API speaks plaintext HTTP and the proxy listener itself has no bearer check. Keep both on loopback or use a secure tunnel and restrict network access. The API rejects requests with an Origin header.

## REST

All routes require `Authorization: Bearer TOKEN`. Use JSON bodies up to 1 MiB. All responses are JSON except acknowledged MCP notifications. Errors include an `error` field. Authentication failures return 401.

```sh
curl -H "Authorization: Bearer $(cat ./local.db.token)" --get \
  --data-urlencode 'filter=req.method eq GET and resp.status >= 200' \
  --data-urlencode 'limit=20' http://127.0.0.1:8090/exchanges
```

| Method and route | Input and result |
| --- | --- |
| GET /health or /version | Engine health and package version |
| GET /project | ID, display name, format version and creation time |
| GET /exchanges | Optional `filter` in the core query language, `limit`, `before`. Returns `items` newest first and `next_before` |
| GET /exchanges/{id} | Summary, request and optional response. Headers are ordered name/value pairs with lossy UTF-8. Each `body_base64` covers at most 256 KiB. Check `body_bytes` and `truncated` |
| GET /search | Required `q`, optional `regex=true` and `limit`. Searches both directions across headers and bodies. Returns hits with offsets, snippets and a truncation flag |
| GET /sitemap | Optional `before` and `limit`. Returns `hosts` mapping each authority to sorted unique paths without queries, plus `next_before` |
| POST /send | `{"target":"http://127.0.0.1:8000","raw":"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"}`. Sends the UTF-8 bytes exactly, validates upstream TLS and records the exchange. Returns `exchange_id`, `status`, `elapsed_ms`. Response capture is limited to 256 KiB |
| GET /settings | Current engine ProxySettings, including sensitive values |
| PUT /settings | Replace, validate and persist ProxySettings. Omitted fields take defaults. Running listeners keep their bindings |
| GET /listeners | Running listeners with ID, address, invisible mode and failure flag |
| POST /listeners | Start a ListenerSpec immediately, e.g. `{"bind":"127.0.0.1:8080","invisible":false}`. Returns listener info |
| DELETE /listeners/{id} | Stop and drain one listener |
| POST /passive-scan | `{"ids":[1,2]}` selects 1–100 exchanges with responses. Runs built-in offline checks, merges into tool document `findings/current` and returns up to 100 affected findings and `total` |
| GET /findings | Optional zero-based `offset` and `limit`. Returns saved `items` and `total` |
| POST /mcp | One JSON-RPC message as described below |

Page limits default to 50 and accept 1–100. Pass each non-null `next_before` as the next `before` until exhausted. Sitemap pagination counts exchanges. Merge paths across pages for a complete tree. See the [query grammar](../workbench-core/src/tools/query.rs) and [proxy settings](../workbench-core/src/engine/settings.rs). Query filters inspect bounded body prefixes. Global search scans the full stored bodies, but reads at most 32 MiB of decoded text from a compressed one, so no match there does not prove the text is absent. Compressed bodies stored above 32 MiB are searched as stored. Filters, search and passive checks read gzip, deflate, br and zstd bodies decoded. Passive checks skip other encodings.

## MCP and permissions

```sh
merryn-server mcp --project ./local.db --policy ./policy.json
```

Stdio uses one JSON-RPC 2.0 message per line, up to 1 MiB. It opens no sockets for incoming clients and exits on EOF. HTTP mode accepts the same requests at `POST /mcp`, with normal bearer authentication. Both transports are stateless and support `initialize`, `ping`, `tools/list` and `tools/call`. Notifications produce no JSON reply (HTTP 202). There is no SSE stream.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"local","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_exchanges","arguments":{"limit":5}}}
```

Both modes accept an optional `--policy PATH` containing a JSON object. These are the defaults.

```json
{
  "list_exchanges": "allow",
  "get_exchange": "allow",
  "search": "allow",
  "sitemap": "allow",
  "list_findings": "allow",
  "run_passive_scan": "ask",
  "send_request": "ask"
}
```

Omitted tools retain defaults. Unknown names or decisions fail startup. Use `deny` to forbid a tool. Headless `ask` returns a tool error. Pre-approve a tool by setting it to `allow` in the policy before launch. The client cannot grant approval in arguments. The tool schemas use the REST parameters, with `id` for get_exchange.

Model results are delimited as untrusted traffic, with embedded angle brackets escaped and the data capped at 64 KiB. Each body is a lossy UTF-8 prefix up to 8 KiB. Sensitive headers are redacted, header search snippets are omitted and findings exclude evidence and notes. URLs, bodies and user prompts may still contain secrets. Review outbound content before sharing it.

## Desktop integration

Use `workbench_core::assistant` on a Tokio worker. Create one `Tools::new(engine_handle, policy)` per project and clone it across chats. Deserialize `Policy` with serde_json or use `Policy::default()`. Construct `Assistant::new(provider, tools)`. The default provider uses Anthropic Messages with `claude-opus-5-5`. For OpenAI-compatible services, use `Provider::openai(full_endpoint_url, model)`. HTTPS uses native roots independently of project proxy settings. Plain HTTP is supported only on literal loopback IPs.

1. Queue a user prompt with `prompt`, `explain(id).await`, `summarize(authority, path).await` or `rewrite(body, instruction)`. The summary uses recent matching metadata. Rewrites return text for the user to review.
2. Display `preview()?`, the exact next JSON body without authentication headers. Call `step(&key).await` for one provider request or `run(&key).await` for automatic continuations. Retrieve the key from the desktop credential store at call time.
3. On `Turn::Pending(call)`, show the tool and arguments, then call `resolve(&call, allow).await`. Handle its returned turn the same way. On `Ready`, preview and continue. On `Complete(text)`, display the answer.

The assistant keeps history in memory, caps each prompt at eight provider rounds and accepts at most 16 calls per reply. Create a fresh conversation when switching projects. The provider key never goes into project storage or recorded traffic.
