<p align="center">
  <a href="https://zentinelproxy.io">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/zentinelproxy/design/main/marks/readme/zentinel-mcp-server-dark.webp">
      <img alt="Zentinel MCP server: Systems without MCP, served as MCP tools." src="https://raw.githubusercontent.com/zentinelproxy/design/main/marks/readme/zentinel-mcp-server-light.webp">
    </picture>
  </a>
</p>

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

It serves two kinds of source: [`http`](#http-tools), where a tool is one
request, and [`sql`](#sql-tools), where a tool is one read-only query on
PostgreSQL or SQLite.

## Install

Binaries for Linux (x86_64 and aarch64, glibc 2.34 or newer) and macOS (Apple
silicon) are on the
[releases page](https://github.com/zentinelproxy/zentinel-mcp-server/releases):

```bash
name=zentinel-mcp-server-0.1.0-linux-x86_64.tar.gz
url=https://github.com/zentinelproxy/zentinel-mcp-server/releases/download/v0.1.0
curl -fsSLO "$url/$name" -O "$url/$name.sha256"
shasum -a 256 -c "$name.sha256"
tar -xzf "$name"
```

Or build it, with Rust and a C compiler (for SQLite):

```bash
cargo build --release --locked    # target/release/zentinel-mcp-server
```

Then check a configuration, and serve it:

```bash
zentinel-mcp-server --config zentinel-mcp-server.kdl check
zentinel-mcp-server --config zentinel-mcp-server.kdl
```

`check` reads the configuration, resolves its secrets, has each database check
the queries written for it, and exits. It fails on anything the server would
refuse at startup.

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

A complete example, with a `sql` source too, is in [`examples/zentinel-mcp-server.kdl`](examples/zentinel-mcp-server.kdl).

**Unknown settings are refused.** A misspelt key is an error at startup, never
a setting that silently keeps its default.

### HTTP tools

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

### SQL tools

```kdl
source "orders" type="sql" {
    postgres env="ORDERS_DATABASE_URL"  // or: sqlite "orders.db"
    timeout-ms 5000                 // per call, waiting for a slot included; default 10000
    max-rows 50                     // longer results are cut off; default 100
    max-response-bytes 262144       // larger results fail the call; default 1 MiB
    max-concurrent 4                // calls in flight, and connections open; default 8
}

tool "customer_orders" source="orders" {
    description "A customer's orders, newest first."
    query """
        SELECT id, placed, total FROM orders
        WHERE customer = :customer AND (:since::date IS NULL OR placed >= :since)
        ORDER BY placed DESC
        """
    argument "customer" type="integer" required=#true
    argument "since" type="string" description="Only orders placed on or after this day, as YYYY-MM-DD."
}
```

A tool is one `SELECT`, `WITH` or `VALUES` statement. Its `:name` parameters and
its declared arguments must be the same set.

- **Arguments are bound**, never put into the query's text. PostgreSQL gives
  each parameter the type its place in the query calls for, so a string
  argument can be compared with a `uuid` or `date` column.
- **An argument left out is `NULL`.** A plain `column = :name` then matches
  nothing, so an optional argument needs a condition like the one above. The
  cast is there because `:since IS NULL` alone does not tell PostgreSQL a type.
- **The database enforces read-only.** PostgreSQL queries run in a `READ ONLY`
  transaction, and SQLite files are opened read-only. That does not limit what
  a query can *read*, nor functions that act outside the transaction, so also
  connect as a role that can read only what these tools need.
- **A query that runs too long is stopped** at the database, not only given up
  on.

The model gets one JSON document, with rows as objects in the order of the
query:

```json
{"rows":[{"id":7,"placed":"2026-02-01","total":12.50}],"truncated":false}
```

`truncated` is `true` when there were more than `max-rows`. A failed query is a
tool error with the database's message, without its details and hints.

Queries are checked by the database at startup, and a misspelt column stops the
server. If PostgreSQL cannot be reached then, the server logs a warning and
starts; calls fail until the database is back.

**TLS.** A PostgreSQL connection to another machine is encrypted and the
server's certificate is checked, as if the URL said `sslmode=require`. Only
`sslmode=disable` in the URL turns that off. Connections to this machine are
not encrypted unless the URL asks for it. Public certificate authorities are
trusted by default; `ca-file "/path/ca.pem"` trusts the ones in the file
instead.

### Credentials

A PostgreSQL connection URL holds a password, so it comes only from `env` or
`file`. A header value may be written in the configuration only if the header is not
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
        matches { path "/mcp" }
        upstream "inventory-mcp"
        mcp {
            tools { allow "get_item" "customer_orders" }
        }
    }
}
```

The path is forwarded unchanged, so the route's path and the server's `path`
must be the same.

**The server does not authenticate its callers.** Anyone who can reach its port
can call every tool, without any of the route's policy. Listen on a loopback
address, or on a network that only Zentinel can reach.

The integration tests run a setup like this: a forbidden tool is left out of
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
```

Some tests need more, and are skipped without it:

| Variable | |
|---|---|
| `ZENTINEL_BIN` | A Zentinel binary, for the tests that run behind it. |
| `TEST_POSTGRES_URL` | A PostgreSQL on `localhost`, as a superuser. The tests make schemas of their own, named `mcp_*`. |
| `TEST_POSTGRES_CA` | The authority that signed its certificate. `scripts/postgres-certificate.sh` makes both. |

CI sets `ZENTINEL_REQUIRED` and `POSTGRES_REQUIRED`, which make these tests fail
instead.

### Releasing

Set `version` in `Cargo.toml` (and `Cargo.lock`) in a pull request, then tag
the merged commit with the same version:

```bash
git tag -a v0.1.0 -m "v0.1.0" && git push origin v0.1.0
```

The release workflow builds each platform, runs the integration tests against
the packaged binary, and publishes only if every platform passes. The
PostgreSQL tests run on Linux only.

## License

Apache-2.0
