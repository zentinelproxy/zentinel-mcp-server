<h3 align="center">Zentinel MCP server</h3>

<p align="center">Serves systems that do not speak MCP as MCP tools, declared one by one in KDL, built to run behind a Zentinel MCP route.</p>

<p align="center">
  <a href="https://github.com/zentinelproxy/zentinel-mcp-server/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/zentinelproxy/zentinel-mcp-server/actions/workflows/ci.yml/badge.svg"></a>
  <img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-9b4d8a?style=flat&labelColor=1f161e">
</p>

<p align="center">
  <a href="https://docs.zentinelproxy.io">Docs</a> &middot;
  <a href="https://github.com/zentinelproxy/zentinel/issues/443">Design (zentinel#443)</a> &middot;
  <a href="https://github.com/zentinelproxy">All repositories</a>
</p>

Most context worth giving a model is not behind an MCP server: an internal
HTTP API, a database, a search index. Wrapping each one in a hand-written MCP
server tends to produce an unguarded process with broad credentials.

`zentinel-mcp-server` serves such systems as MCP tools from configuration
alone. Each tool is declared explicitly, with its name, its description and its
arguments, so the tool surface a model sees is exactly the one you wrote.
Nothing is generated from a specification at runtime.

It is built to run **behind a Zentinel MCP route**, which supplies what a bare
MCP server lacks:

- tool allow and deny lists, enforced from the request body;
- listings filtered to what the route allows;
- OAuth and per-client tool scoping;
- a per-tool audit trail and metrics;
- per-tool rate limits;
- several servers multiplexed behind one endpoint, with name prefixes;
- health checks and failover.

> **Status:** first slice. The `http` source is implemented; `sql`
> (PostgreSQL and SQLite, read-only named queries) is next. There is no
> release yet: build from source.

## Build

```bash
cargo build --release
./target/release/zentinel-mcp-server --config zentinel-mcp-server.kdl check
./target/release/zentinel-mcp-server --config zentinel-mcp-server.kdl
```

`check` reads the configuration, resolves its secrets and exits; it fails on
anything the server would refuse at startup.

## Configuration

```kdl
server {
    listen "127.0.0.1:8090"
    path "/mcp"                     // default "/mcp"
    name "inventory"                // serverInfo name
    max-request-bytes 1048576       // default 1 MiB
}

source "inventory-api" type="http" {
    base-url "https://inventory.internal.example/api/v2"
    timeout-ms 5000                 // per call, waiting for a slot included; default 10000
    max-response-bytes 262144       // larger responses fail the call; default 1 MiB
    max-concurrent 8                // calls in flight to this source; default 16
    header "Accept" value="application/json"
    header "Authorization" env="INVENTORY_TOKEN" prefix="Bearer "
}

tool "get_item" source="inventory-api" {
    description "Look up one inventory item by its SKU."
    method "GET"
    path "/items/{sku}"
    argument "sku" type="string" in="path" required=#true description="The item's SKU."
    argument "include_reserved" type="boolean" in="query"
}
```

A complete example is in [`examples/zentinel-mcp-server.kdl`](examples/zentinel-mcp-server.kdl).

**Unknown settings are refused.** A misspelt key is an error at startup, never
a setting that silently keeps its default.

### Tools

| Setting | |
|---|---|
| `description` | Required. What the model reads to decide whether to call the tool, so it is worth writing well. |
| `method` | `GET`, `POST`, `PUT`, `PATCH` or `DELETE`. |
| `path` | Under the source's `base-url`, with a `{name}` slot for each path argument. |
| `argument "name"` | `type` (`string`, `integer`, `number`, `boolean`), `in` (`path`, `query`, `body`), optional `required` and `description`. |

The tool's input schema is generated from its arguments, and every call is
checked against the same declaration. Arguments that are missing, of the wrong
type or not declared are refused before anything is sent, and the model gets a
tool error saying why.

- **Path arguments** fill one path segment each and are percent-encoded, so a
  `/` in a value is `%2F`. The values `.` and `..` are refused, and the
  finished URL must still be under `base-url`.
- **Query arguments** are encoded by the URL builder.
- **Body arguments** form a JSON object, sent with `POST`, `PUT` or `PATCH`.
- **Redirects** are not followed.

The backend's response body is returned to the model as text. A non-2xx
status, a timeout, or a response over `max-response-bytes` is a tool error
(`isError: true`) that says what happened.

### Credentials

A header value may be written in the configuration only if the header is not
a credential. `Authorization`, `Proxy-Authorization` and `Cookie` are refused,
and so is any header whose name contains `token`, `key`, `secret`, `password`
or `auth`. Credentials come from the environment or a file:

```kdl
header "Authorization" env="INVENTORY_TOKEN" prefix="Bearer "
header "X-Api-Key" file="/run/secrets/inventory-key"
```

They are resolved at startup, so a missing one stops the server instead of
failing calls. They are never logged.

## Behind Zentinel

Point an MCP route at the server like any MCP upstream:

```kdl
upstreams {
    upstream "inventory-mcp" { target "127.0.0.1:8090" }
}
routes {
    route "inventory" {
        matches { path "/mcp/inventory" }
        upstream "inventory-mcp"
        mcp {
            tools { allow "get_item" "search_items" }
        }
    }
}
```

The integration tests run exactly this: a forbidden tool is left out of
`tools/list` and refused by Zentinel, and the tests check that it never
reaches the backend.

## Protocol

Stateless MCP over Streamable HTTP, answering on **2026-07-28** and on the
earlier revisions **2025-03-26**, **2025-06-18** and **2025-11-25**:

- `server/discover`, `initialize`, `ping`, `tools/list` and `tools/call`.
  Resources and prompts are not served yet.
- Every reply is one `application/json` document; nothing is streamed. `GET`
  on the endpoint is `405`.
- No `Mcp-Session-Id` is issued, so any instance can answer any request and no
  session store or client affinity is needed.
- On 2026-07-28, a request whose `MCP-Protocol-Version`, `Mcp-Method` or
  `Mcp-Name` headers disagree with its body is refused (`-32020`, `400`).
- A request carrying an `Origin` header for a different host is refused
  (`403`), as Streamable HTTP requires against DNS rebinding.

`GET /healthz` answers `200` for health checks.

## Development

```bash
cargo test
ZENTINEL_BIN=/path/to/zentinel cargo test     # also run the tests behind Zentinel
```

Without `ZENTINEL_BIN`, the tests that run behind Zentinel are skipped. CI
sets `ZENTINEL_REQUIRED`, which makes them fail instead.

## License

Apache-2.0
