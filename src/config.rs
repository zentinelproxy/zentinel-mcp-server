//! Configuration, read from KDL.
//!
//! Strict by construction: every node, argument and property is either one
//! this module reads or an error. KDL parsers accept anything well-formed, so a
//! misspelt key would otherwise parse into nothing and leave a default in its
//! place, which is the failure this project exists to avoid.
//!
//! Tools are declared one by one. Nothing is generated from a specification at
//! runtime: the tool surface a model sees is exactly the one written here.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kdl::{KdlDocument, KdlNode, KdlValue};
use tokio_postgres::config::{Host, SslMode};
use url::Url;

use crate::query::{self, Dialect, Query};

/// A configuration that could not be used, with where it went wrong.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

fn err<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(msg.into()))
}

/// The whole configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub sources: BTreeMap<String, Source>,
    pub tools: Vec<Tool>,
}

/// Where and how the server listens.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to listen on.
    pub listen: SocketAddr,
    /// The MCP endpoint's path.
    pub path: String,
    /// The name in `serverInfo`.
    pub name: String,
    /// Largest request body read.
    pub max_request_bytes: usize,
}

/// A system tools are served from.
#[derive(Debug, Clone)]
pub enum Source {
    Http(HttpSource),
    Sql(SqlSource),
}

/// A database queried over SQL.
#[derive(Debug, Clone)]
pub struct SqlSource {
    pub database: Database,
    /// How long one tool call may take, waiting for a slot included.
    pub timeout: Duration,
    /// Most rows returned; a longer result is cut off and marked as such.
    pub max_rows: usize,
    /// Largest result returned; a larger one fails the call.
    pub max_response_bytes: usize,
    /// Calls to this source in flight at once, and so connections open.
    pub max_concurrent: usize,
}

/// The database behind a `sql` source.
#[derive(Debug, Clone)]
pub enum Database {
    Postgres {
        /// `Debug` on this type leaves the password out.
        connection: Box<tokio_postgres::Config>,
        /// The only certificate authorities trusted, instead of the public
        /// ones.
        ca_file: Option<PathBuf>,
    },
    Sqlite {
        path: PathBuf,
    },
}

impl Database {
    fn dialect(&self) -> Dialect {
        match self {
            Self::Postgres { .. } => Dialect::Postgres,
            Self::Sqlite { .. } => Dialect::Sqlite,
        }
    }
}

/// A source reached over HTTP.
#[derive(Debug, Clone)]
pub struct HttpSource {
    /// Every request goes to a path under this URL.
    pub base_url: Url,
    /// How long one tool call may take, waiting for a slot included.
    pub timeout: Duration,
    /// Largest response body read; a larger one fails the call.
    pub max_response_bytes: usize,
    /// Calls to this source in flight at once.
    pub max_concurrent: usize,
    /// Headers sent on every request.
    pub headers: Vec<Header>,
}

/// A header a source sends, with its value already resolved.
#[derive(Clone)]
pub struct Header {
    pub name: String,
    pub value: String,
}

impl std::fmt::Debug for Header {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Values may be credentials.
        write!(f, "Header({}: <redacted>)", self.name)
    }
}

/// One tool, as declared.
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub source: String,
    pub action: Action,
    pub arguments: Vec<Argument>,
}

/// What a tool does at its source.
#[derive(Debug, Clone)]
pub enum Action {
    /// One request to an `http` source.
    Request {
        method: Method,
        /// Path template under the source's base URL, with `{argument}` slots.
        path: String,
    },
    /// One query to a `sql` source.
    Query(Query),
}

/// HTTP methods a tool may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }

    fn has_body(self) -> bool {
        matches!(self, Self::Post | Self::Put | Self::Patch)
    }
}

/// One argument of a tool.
#[derive(Debug, Clone)]
pub struct Argument {
    pub name: String,
    pub kind: ArgType,
    pub required: bool,
    pub description: Option<String>,
    pub location: Location,
}

/// The JSON type an argument must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgType {
    String,
    Integer,
    Number,
    Boolean,
}

impl ArgType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }
}

/// Where an argument goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Path,
    Query,
    Body,
    /// Bound to a parameter of a `sql` tool's query.
    Parameter,
}

/// Header names whose value is a credential, and so may not be written in
/// the configuration.
fn is_sensitive_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "authorization" | "proxy-authorization" | "cookie"
    ) || ["token", "key", "secret", "password", "auth"]
        .iter()
        .any(|w| n.contains(w))
}

/// Tool names: what MCP clients and Zentinel's `Mcp-Name` header carry
/// verbatim, so plain ASCII only.
fn valid_tool_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Argument names: also used as JSON keys and query parameter names.
fn valid_argument_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Config {
    /// Read and check a configuration file. Secrets are resolved here, so a
    /// missing one stops the server from starting rather than failing calls.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&text, path.parent().unwrap_or(Path::new(".")))
    }

    /// Parse a configuration. Relative `file` paths are taken from `base`.
    pub fn parse(text: &str, base: &Path) -> Result<Config, ConfigError> {
        let doc: KdlDocument = text
            .parse()
            .map_err(|e: kdl::KdlError| ConfigError(format!("not valid KDL: {e}")))?;

        let mut server = None;
        let mut sources = BTreeMap::new();
        let mut tool_nodes = Vec::new();

        for node in doc.nodes() {
            match node.name().value() {
                "server" => {
                    if server.is_some() {
                        return err("`server` is given more than once");
                    }
                    server = Some(parse_server(node)?);
                }
                "source" => {
                    let (name, source) = parse_source(node, base)?;
                    if sources.insert(name.clone(), source).is_some() {
                        return err(format!("source \"{name}\" is declared more than once"));
                    }
                }
                "tool" => tool_nodes.push(node),
                other => return err(format!("unknown top-level node `{other}`")),
            }
        }

        let server = server.ok_or_else(|| ConfigError("a `server` block is required".into()))?;
        if tool_nodes.is_empty() {
            return err("no tools are declared");
        }
        // After every source is known: what a tool takes depends on its
        // source's type.
        let mut tools: Vec<Tool> = Vec::new();
        for node in tool_nodes {
            let tool = parse_tool(node, &sources)?;
            if tools.iter().any(|t| t.name == tool.name) {
                return err(format!("tool \"{}\" is declared more than once", tool.name));
            }
            tools.push(tool);
        }
        Ok(Config {
            server,
            sources,
            tools,
        })
    }
}

/// Reads one node's entries and children, and refuses anything left unread.
struct Reader<'a> {
    node: &'a KdlNode,
    what: String,
    args_used: usize,
    props_used: BTreeSet<String>,
}

impl<'a> Reader<'a> {
    fn new(node: &'a KdlNode, what: impl Into<String>) -> Self {
        Self {
            node,
            what: what.into(),
            args_used: 0,
            props_used: BTreeSet::new(),
        }
    }

    fn args(&self) -> Vec<&'a KdlValue> {
        self.node
            .entries()
            .iter()
            .filter(|e| e.name().is_none())
            .map(|e| e.value())
            .collect()
    }

    /// The only argument, which must be a string.
    fn string_arg(&mut self) -> Result<String, ConfigError> {
        let args = self.args();
        match args.as_slice() {
            [KdlValue::String(s)] => {
                self.args_used = 1;
                Ok(s.clone())
            }
            _ => err(format!("{} takes one string", self.what)),
        }
    }

    /// The only argument, which must be a non-negative integer.
    fn uint_arg(&mut self) -> Result<u64, ConfigError> {
        let args = self.args();
        match args.as_slice() {
            [KdlValue::Integer(i)] if *i >= 0 && *i <= i128::from(u64::MAX) => {
                self.args_used = 1;
                Ok(*i as u64)
            }
            _ => err(format!("{} takes one non-negative integer", self.what)),
        }
    }

    fn prop(&mut self, key: &str) -> Option<&'a KdlValue> {
        let v = self
            .node
            .entries()
            .iter()
            .find(|e| e.name().map(|n| n.value()) == Some(key))
            .map(|e| e.value());
        if v.is_some() {
            self.props_used.insert(key.to_string());
        }
        v
    }

    fn string_prop(&mut self, key: &str) -> Result<Option<String>, ConfigError> {
        match self.prop(key) {
            None => Ok(None),
            Some(KdlValue::String(s)) => Ok(Some(s.clone())),
            Some(_) => err(format!("{}: `{key}` must be a string", self.what)),
        }
    }

    fn bool_prop(&mut self, key: &str) -> Result<Option<bool>, ConfigError> {
        match self.prop(key) {
            None => Ok(None),
            Some(KdlValue::Bool(b)) => Ok(Some(*b)),
            Some(_) => err(format!("{}: `{key}` must be #true or #false", self.what)),
        }
    }

    fn children(&self) -> &'a [KdlNode] {
        self.node.children().map(|d| d.nodes()).unwrap_or(&[])
    }

    /// Refuse arguments and properties nothing read.
    fn finish(self) -> Result<(), ConfigError> {
        let args = self.args().len();
        if args > self.args_used {
            return err(format!("{}: unexpected argument", self.what));
        }
        for e in self.node.entries() {
            if let Some(name) = e.name() {
                if !self.props_used.contains(name.value()) {
                    return err(format!(
                        "{}: unknown property `{}`",
                        self.what,
                        name.value()
                    ));
                }
            }
        }
        Ok(())
    }

    /// Refuse children, for a node that has none.
    fn no_children(&self) -> Result<(), ConfigError> {
        if !self.children().is_empty() {
            return err(format!("{} takes no block", self.what));
        }
        Ok(())
    }
}

/// A leaf setting: `name value` with no properties or block.
fn leaf<'a>(node: &'a KdlNode, ctx: &str) -> Reader<'a> {
    Reader::new(node, format!("{ctx} > `{}`", node.name().value()))
}

fn parse_server(node: &KdlNode) -> Result<ServerConfig, ConfigError> {
    let r = Reader::new(node, "`server`");
    let mut listen = None;
    let mut path = "/mcp".to_string();
    let mut name = "zentinel-mcp-server".to_string();
    let mut max_request_bytes = 1024 * 1024;
    let mut seen = BTreeSet::new();
    for child in r.children() {
        let key = child.name().value();
        if !seen.insert(key) {
            return err(format!("`server` > `{key}` is given more than once"));
        }
        let mut c = leaf(child, "`server`");
        c.no_children()?;
        match key {
            "listen" => {
                let v = c.string_arg()?;
                listen = Some(v.parse::<SocketAddr>().map_err(|e| {
                    ConfigError(format!(
                        "`server` > `listen`: \"{v}\" is not an address: {e}"
                    ))
                })?);
            }
            "path" => {
                path = c.string_arg()?;
                if !path.starts_with('/') {
                    return err("`server` > `path` must start with `/`");
                }
            }
            "name" => name = c.string_arg()?,
            "max-request-bytes" => {
                max_request_bytes = positive(c.uint_arg()?, "`server` > `max-request-bytes`")?
            }
            other => return err(format!("unknown setting `server` > `{other}`")),
        }
        c.finish()?;
    }
    r.finish()?;
    Ok(ServerConfig {
        listen: listen.ok_or_else(|| ConfigError("`server` > `listen` is required".into()))?,
        path,
        name,
        max_request_bytes,
    })
}

fn positive(v: u64, what: &str) -> Result<usize, ConfigError> {
    if v == 0 {
        return err(format!("{what} must be greater than 0"));
    }
    usize::try_from(v).map_err(|_| ConfigError(format!("{what} is too large")))
}

fn parse_source(node: &KdlNode, base: &Path) -> Result<(String, Source), ConfigError> {
    let mut r = Reader::new(node, "`source`");
    let name = r.string_arg()?;
    let what = format!("source \"{name}\"");
    r.what = what.clone();
    let kind = r
        .string_prop("type")?
        .ok_or_else(|| ConfigError(format!("{what}: `type` is required")))?;
    let source = match kind.as_str() {
        "http" => Source::Http(parse_http_source(&r, &what, base)?),
        "sql" => Source::Sql(parse_sql_source(&r, &what, base)?),
        other => {
            return err(format!(
                "{what}: unknown type \"{other}\" (known: http, sql)"
            ))
        }
    };
    r.finish()?;
    Ok((name, source))
}

fn parse_http_source(r: &Reader, what: &str, base: &Path) -> Result<HttpSource, ConfigError> {
    let mut base_url = None;
    let mut timeout = Duration::from_secs(10);
    let mut max_response_bytes = 1024 * 1024;
    let mut max_concurrent = 16;
    let mut headers: Vec<Header> = Vec::new();
    let mut seen = BTreeSet::new();
    for child in r.children() {
        let key = child.name().value();
        if key != "header" && !seen.insert(key) {
            return err(format!("{what} > `{key}` is given more than once"));
        }
        let mut c = leaf(child, what);
        c.no_children()?;
        match key {
            "base-url" => {
                let v = c.string_arg()?;
                let url =
                    Url::parse(&v).map_err(|e| ConfigError(format!("{what} > `base-url`: {e}")))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return err(format!("{what} > `base-url` must be http or https"));
                }
                if url.query().is_some() || url.fragment().is_some() {
                    return err(format!(
                        "{what} > `base-url` may not have a query or fragment"
                    ));
                }
                base_url = Some(url);
            }
            "timeout-ms" => {
                timeout = Duration::from_millis(positive(
                    c.uint_arg()?,
                    &format!("{what} > `timeout-ms`"),
                )? as u64)
            }
            "max-response-bytes" => {
                max_response_bytes =
                    positive(c.uint_arg()?, &format!("{what} > `max-response-bytes`"))?
            }
            "max-concurrent" => {
                max_concurrent = positive(c.uint_arg()?, &format!("{what} > `max-concurrent`"))?
            }
            "header" => {
                let header = parse_header(&mut c, what, base)?;
                if headers
                    .iter()
                    .any(|h| h.name.eq_ignore_ascii_case(&header.name))
                {
                    return err(format!(
                        "{what}: header \"{}\" is given more than once",
                        header.name
                    ));
                }
                headers.push(header);
            }
            other => return err(format!("unknown setting {what} > `{other}`")),
        }
        c.finish()?;
    }
    Ok(HttpSource {
        base_url: base_url
            .ok_or_else(|| ConfigError(format!("{what} > `base-url` is required")))?,
        timeout,
        max_response_bytes,
        max_concurrent,
        headers,
    })
}

fn parse_sql_source(r: &Reader, what: &str, base: &Path) -> Result<SqlSource, ConfigError> {
    let mut postgres = None;
    let mut sqlite = None;
    let mut ca_file = None;
    let mut timeout = Duration::from_secs(10);
    let mut max_rows = 100;
    let mut max_response_bytes = 1024 * 1024;
    let mut max_concurrent = 8;
    let mut seen = BTreeSet::new();
    for child in r.children() {
        let key = child.name().value();
        if !seen.insert(key) {
            return err(format!("{what} > `{key}` is given more than once"));
        }
        let mut c = leaf(child, what);
        c.no_children()?;
        let ctx = format!("{what} > `{key}`");
        match key {
            "postgres" => postgres = Some(parse_postgres(&mut c, &ctx, base)?),
            "sqlite" => sqlite = Some(resolve(base, &c.string_arg()?)),
            "ca-file" => ca_file = Some(resolve(base, &c.string_arg()?)),
            "timeout-ms" => {
                timeout = Duration::from_millis(positive(c.uint_arg()?, &ctx)? as u64);
            }
            "max-rows" => {
                max_rows = positive(c.uint_arg()?, &ctx)?;
                if max_rows > 1_000_000 {
                    return err(format!("{ctx} may be at most 1000000"));
                }
            }
            "max-response-bytes" => max_response_bytes = positive(c.uint_arg()?, &ctx)?,
            "max-concurrent" => max_concurrent = positive(c.uint_arg()?, &ctx)?,
            other => return err(format!("unknown setting {what} > `{other}`")),
        }
        c.finish()?;
    }
    let database = match (postgres, sqlite) {
        (Some(connection), None) => {
            if ca_file.is_some() && connection.get_ssl_mode() != SslMode::Require {
                return err(format!(
                    "{what} > `ca-file` is given, but this connection does not use TLS; \
                     add `sslmode=require` to the URL"
                ));
            }
            Database::Postgres {
                connection,
                ca_file,
            }
        }
        (None, Some(path)) => {
            if ca_file.is_some() {
                return err(format!("{what} > `ca-file` goes with `postgres`"));
            }
            Database::Sqlite { path }
        }
        _ => {
            return err(format!(
                "{what}: give exactly one of `postgres` or `sqlite`"
            ))
        }
    };
    Ok(SqlSource {
        database,
        timeout,
        max_rows,
        max_response_bytes,
        max_concurrent,
    })
}

/// `postgres env="VAR"` or `postgres file="/path"`: a connection URL, which
/// holds the password and so is never written in the configuration.
fn parse_postgres(
    c: &mut Reader,
    ctx: &str,
    base: &Path,
) -> Result<Box<tokio_postgres::Config>, ConfigError> {
    if !c.args().is_empty() {
        return err(format!(
            "{ctx}: the connection URL holds a credential and may not be written in the \
             configuration; use env=\"VAR\" or file=\"/path\""
        ));
    }
    let env = c.string_prop("env")?;
    let file = c.string_prop("file")?;
    let Some(url) = secret(env, file, ctx, base)? else {
        return err(format!("{ctx}: give exactly one of `env` or `file`"));
    };
    // The parser's error is left out, since it can quote part of the URL.
    let mut connection: tokio_postgres::Config = url.parse().map_err(|_| {
        ConfigError(format!(
            "{ctx}: not a valid connection URL (postgres://user:password@host/database; \
             sslmode is disable or require)"
        ))
    })?;
    if connection.get_hosts().is_empty() {
        return err(format!("{ctx}: the connection URL names no host"));
    }
    // `prefer`, the default, would fall back to an unencrypted connection
    // whenever the other side says it has no TLS. Off this machine TLS is
    // required unless the URL says `sslmode=disable`.
    if connection.get_ssl_mode() == SslMode::Prefer {
        connection.ssl_mode(if is_local(&connection) {
            SslMode::Disable
        } else {
            SslMode::Require
        });
    }
    if connection.get_application_name().is_none() {
        connection.application_name("zentinel-mcp-server");
    }
    Ok(Box::new(connection))
}

/// Whether every address a connection may use is on this machine.
fn is_local(connection: &tokio_postgres::Config) -> bool {
    connection.get_hostaddrs().iter().all(|a| a.is_loopback())
        && connection.get_hosts().iter().all(|h| match h {
            Host::Tcp(name) => {
                name == "localhost" || name.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
            }
            #[cfg(unix)]
            Host::Unix(_) => true,
        })
}

/// A secret from an environment variable or a file; `None` unless exactly one
/// of them is given.
fn secret(
    env: Option<String>,
    file: Option<String>,
    ctx: &str,
    base: &Path,
) -> Result<Option<String>, ConfigError> {
    match (env, file) {
        (Some(var), None) => std::env::var(&var)
            .map(Some)
            .map_err(|_| ConfigError(format!("{ctx}: environment variable {var} is not set"))),
        (None, Some(path)) => {
            let path = resolve(base, &path);
            let v = std::fs::read_to_string(&path)
                .map_err(|e| ConfigError(format!("{ctx}: cannot read {}: {e}", path.display())))?;
            Ok(Some(v.trim_end_matches(['\r', '\n']).to_string()))
        }
        _ => Ok(None),
    }
}

/// `header "Name" value="..."`, `env="VAR"` or `file="/path"`, with an
/// optional `prefix` for the latter two (`prefix="Bearer "`).
fn parse_header(c: &mut Reader, what: &str, base: &Path) -> Result<Header, ConfigError> {
    let name = c.string_arg()?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return err(format!("{what}: \"{name}\" is not a header name"));
    }
    let ctx = format!("{what} > header \"{name}\"");
    let literal = c.string_prop("value")?;
    let env = c.string_prop("env")?;
    let file = c.string_prop("file")?;
    let prefix = c.string_prop("prefix")?;
    let value = match (literal, env, file) {
        (Some(v), None, None) => {
            if prefix.is_some() {
                return err(format!("{ctx}: `prefix` goes with `env` or `file`"));
            }
            if is_sensitive_header(&name) {
                return err(format!(
                    "{ctx}: a credential may not be written in the configuration; \
                     use env=\"VAR\" or file=\"/path\""
                ));
            }
            v
        }
        (None, env, file) => match secret(env, file, &ctx, base)? {
            Some(v) => format!("{}{v}", prefix.unwrap_or_default()),
            None => {
                return err(format!(
                    "{ctx}: give exactly one of `value`, `env` or `file`"
                ))
            }
        },
        _ => {
            return err(format!(
                "{ctx}: give exactly one of `value`, `env` or `file`"
            ))
        }
    };
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return err(format!("{ctx}: the value contains a line break"));
    }
    Ok(Header { name, value })
}

fn resolve(base: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn parse_tool(node: &KdlNode, sources: &BTreeMap<String, Source>) -> Result<Tool, ConfigError> {
    let mut r = Reader::new(node, "`tool`");
    let name = r.string_arg()?;
    if !valid_tool_name(&name) {
        return err(format!(
            "tool \"{name}\": names are 1-128 characters of A-Z, a-z, 0-9, `_`, `-` and `.`"
        ));
    }
    let what = format!("tool \"{name}\"");
    r.what = what.clone();
    let source = r
        .string_prop("source")?
        .ok_or_else(|| ConfigError(format!("{what}: `source` is required")))?;
    let dialect = match sources.get(&source) {
        Some(Source::Http(_)) => None,
        Some(Source::Sql(s)) => Some(s.database.dialect()),
        None => {
            return err(format!(
                "{what} names source \"{source}\", which is not declared"
            ))
        }
    };

    let mut description = None;
    let mut method = None;
    let mut path = None;
    let mut sql = None;
    let mut arguments: Vec<Argument> = Vec::new();
    let mut seen = BTreeSet::new();
    for child in r.children() {
        let key = child.name().value();
        if key != "argument" && !seen.insert(key) {
            return err(format!("{what} > `{key}` is given more than once"));
        }
        let mut c = leaf(child, &what);
        c.no_children()?;
        match key {
            "description" => {
                let d = c.string_arg()?;
                if d.trim().is_empty() {
                    return err(format!("{what} > `description` is empty"));
                }
                description = Some(d);
            }
            "method" if dialect.is_none() => {
                let m = c.string_arg()?;
                method = Some(match m.as_str() {
                    "GET" => Method::Get,
                    "POST" => Method::Post,
                    "PUT" => Method::Put,
                    "PATCH" => Method::Patch,
                    "DELETE" => Method::Delete,
                    _ => return err(format!("{what} > `method`: \"{m}\" is not a method")),
                });
            }
            "path" if dialect.is_none() => {
                let p = c.string_arg()?;
                if !p.starts_with('/') {
                    return err(format!("{what} > `path` must start with `/`"));
                }
                if p.contains(['?', '#']) {
                    return err(format!(
                        "{what} > `path` may not contain `?` or `#`; declare query arguments"
                    ));
                }
                path = Some(p);
            }
            "query" if dialect.is_some() => sql = Some(c.string_arg()?),
            "method" | "path" => {
                return err(format!("{what} > `{key}` goes with an http source"));
            }
            "query" => return err(format!("{what} > `query` goes with a sql source")),
            "argument" => {
                let arg = parse_argument(&mut c, &what, dialect.is_some())?;
                if arguments.iter().any(|a| a.name == arg.name) {
                    return err(format!(
                        "{what}: argument \"{}\" is declared twice",
                        arg.name
                    ));
                }
                arguments.push(arg);
            }
            other => return err(format!("unknown setting {what} > `{other}`")),
        }
        c.finish()?;
    }
    r.finish()?;

    let description =
        description.ok_or_else(|| ConfigError(format!("{what} > `description` is required")))?;
    let action = match dialect {
        None => request_action(&what, method, path, &arguments)?,
        Some(dialect) => query_action(&what, sql, dialect, &arguments)?,
    };
    Ok(Tool {
        name,
        description,
        source,
        action,
        arguments,
    })
}

fn request_action(
    what: &str,
    method: Option<Method>,
    path: Option<String>,
    arguments: &[Argument],
) -> Result<Action, ConfigError> {
    let method = method.ok_or_else(|| ConfigError(format!("{what} > `method` is required")))?;
    let path = path.ok_or_else(|| ConfigError(format!("{what} > `path` is required")))?;

    // Every `{slot}` names a required path argument, and every path argument
    // has a slot.
    let slots = path_slots(&path).map_err(|e| ConfigError(format!("{what} > `path`: {e}")))?;
    for slot in &slots {
        match arguments.iter().find(|a| &a.name == slot) {
            Some(a) if a.location == Location::Path && a.required => {}
            Some(_) => {
                return err(format!(
                    "{what}: `{{{slot}}}` in the path needs argument \"{slot}\" with in=\"path\" required=#true"
                ))
            }
            None => {
                return err(format!(
                    "{what}: `{{{slot}}}` in the path is not a declared argument"
                ))
            }
        }
    }
    for a in arguments {
        if a.location == Location::Path && !slots.contains(&a.name) {
            return err(format!(
                "{what}: path argument \"{}\" has no `{{{}}}` in the path",
                a.name, a.name
            ));
        }
        if a.location == Location::Body && !method.has_body() {
            return err(format!(
                "{what}: body argument \"{}\" needs method POST, PUT or PATCH",
                a.name
            ));
        }
    }
    Ok(Action::Request { method, path })
}

/// The query's `:name` parameters and the declared arguments must be the same
/// set.
fn query_action(
    what: &str,
    sql: Option<String>,
    dialect: Dialect,
    arguments: &[Argument],
) -> Result<Action, ConfigError> {
    let sql = sql.ok_or_else(|| ConfigError(format!("{what} > `query` is required")))?;
    let query =
        query::parse(&sql, dialect).map_err(|e| ConfigError(format!("{what} > `query`: {e}")))?;
    for p in &query.parameters {
        if !arguments.iter().any(|a| &a.name == p) {
            return err(format!(
                "{what}: `:{p}` in the query is not a declared argument"
            ));
        }
    }
    for a in arguments {
        if !query.parameters.contains(&a.name) {
            return err(format!(
                "{what}: argument \"{}\" has no `:{}` in the query",
                a.name, a.name
            ));
        }
    }
    Ok(Action::Query(query))
}

fn parse_argument(c: &mut Reader, what: &str, sql: bool) -> Result<Argument, ConfigError> {
    let name = c.string_arg()?;
    if !valid_argument_name(&name) {
        return err(format!(
            "{what}: argument names are 1-64 characters of A-Z, a-z, 0-9, `_` and `-`"
        ));
    }
    let ctx = format!("{what} > argument \"{name}\"");
    let kind = match c.string_prop("type")?.as_deref() {
        Some("string") => ArgType::String,
        Some("integer") => ArgType::Integer,
        Some("number") => ArgType::Number,
        Some("boolean") => ArgType::Boolean,
        Some(other) => {
            return err(format!(
                "{ctx}: type \"{other}\" is not one of string, integer, number, boolean"
            ))
        }
        None => return err(format!("{ctx}: `type` is required")),
    };
    let location = match c.string_prop("in")?.as_deref() {
        None if sql => Location::Parameter,
        Some(_) if sql => return err(format!("{ctx}: `in` goes with an http source")),
        Some("path") => Location::Path,
        Some("query") => Location::Query,
        Some("body") => Location::Body,
        Some(other) => return err(format!("{ctx}: in=\"{other}\" is not path, query or body")),
        None => return err(format!("{ctx}: `in` is required")),
    };
    let required = c.bool_prop("required")?.unwrap_or(false);
    let description = c.string_prop("description")?;
    Ok(Argument {
        name,
        kind,
        required,
        description,
        location,
    })
}

/// The `{name}` slots of a path template, in order.
pub fn path_slots(path: &str) -> Result<Vec<String>, String> {
    let mut slots = Vec::new();
    let mut rest = path;
    while let Some(open) = rest.find(['{', '}']) {
        if rest.as_bytes()[open] == b'}' {
            return Err("`}` without `{`".into());
        }
        let after = &rest[open + 1..];
        let close = after.find('}').ok_or("`{` without `}`")?;
        let name = &after[..close];
        if name.contains('{') || !valid_argument_name(name) {
            return Err(format!("`{{{name}}}` is not a slot"));
        }
        if slots.iter().any(|s| s == name) {
            return Err(format!("`{{{name}}}` appears twice"));
        }
        slots.push(name.to_string());
        rest = &after[close + 1..];
    }
    Ok(slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
server { listen "127.0.0.1:0" }
source "api" type="http" {
    base-url "http://127.0.0.1:9/v1"
}
tool "get_item" source="api" {
    description "Fetch one item by id."
    method "GET"
    path "/items/{id}"
    argument "id" type="string" in="path" required=#true
    argument "verbose" type="boolean" in="query"
}
"#;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("."))
    }

    fn http(c: &Config) -> &HttpSource {
        match &c.sources["api"] {
            Source::Http(s) => s,
            other => panic!("{other:?}"),
        }
    }

    fn refused(text: &str) -> String {
        parse(text).expect_err("should be refused").to_string()
    }

    #[test]
    fn a_complete_configuration_reads_back() {
        let c = parse(BASE).unwrap();
        assert_eq!(c.server.path, "/mcp");
        assert_eq!(c.server.max_request_bytes, 1024 * 1024);
        let s = http(&c);
        assert_eq!(s.base_url.as_str(), "http://127.0.0.1:9/v1");
        assert_eq!(s.timeout, Duration::from_secs(10));
        let t = &c.tools[0];
        assert_eq!(t.name, "get_item");
        assert!(matches!(
            t.action,
            Action::Request {
                method: Method::Get,
                ..
            }
        ));
        assert_eq!(t.arguments.len(), 2);
        assert!(t.arguments[0].required);
        assert_eq!(t.arguments[1].location, Location::Query);
    }

    #[test]
    fn non_default_values_are_read_not_defaulted() {
        let text = BASE
            .replace(
                r#"server { listen "127.0.0.1:0" }"#,
                r#"server {
    listen "127.0.0.1:0"
    path "/tools"
    name "inventory"
    max-request-bytes 2048
}"#,
            )
            .replace(
                r#"base-url "http://127.0.0.1:9/v1""#,
                r#"base-url "http://127.0.0.1:9/v1"
    timeout-ms 1500
    max-response-bytes 4096
    max-concurrent 3
    header "Accept" value="application/json""#,
            );
        let c = parse(&text).unwrap();
        assert_eq!(c.server.path, "/tools");
        assert_eq!(c.server.name, "inventory");
        assert_eq!(c.server.max_request_bytes, 2048);
        let s = http(&c);
        assert_eq!(s.timeout, Duration::from_millis(1500));
        assert_eq!(s.max_response_bytes, 4096);
        assert_eq!(s.max_concurrent, 3);
        assert_eq!(s.headers[0].name, "Accept");
        assert_eq!(s.headers[0].value, "application/json");
    }

    #[test]
    fn unknown_keys_are_refused_at_every_level() {
        assert!(refused(&format!("{BASE}\nunknown 1")).contains("unknown top-level node"));
        assert!(refused(&BASE.replace("listen", "listne")).contains("listne"));
        assert!(refused(&BASE.replace("base-url", "baseurl")).contains("baseurl"));
        assert!(refused(&BASE.replace(r#"method "GET""#, r#"methd "GET""#)).contains("methd"));
        assert!(refused(&BASE.replace("required=#true", "requird=#true")).contains("requird"));
        assert!(
            refused(&BASE.replace(r#"source="api" {"#, r#"source="api" extra=1 {"#))
                .contains("extra")
        );
    }

    #[test]
    fn a_literal_credential_is_refused() {
        let text = BASE.replace(
            r#"base-url "http://127.0.0.1:9/v1""#,
            r#"base-url "http://127.0.0.1:9/v1"
    header "Authorization" value="Bearer abc""#,
        );
        assert!(refused(&text).contains("credential"));
        let text = BASE.replace(
            r#"base-url "http://127.0.0.1:9/v1""#,
            r#"base-url "http://127.0.0.1:9/v1"
    header "X-Api-Key" value="abc""#,
        );
        assert!(refused(&text).contains("credential"));
    }

    #[test]
    fn credentials_come_from_a_file_with_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("token"), "s3cret\n").unwrap();
        let text = BASE.replace(
            r#"base-url "http://127.0.0.1:9/v1""#,
            r#"base-url "http://127.0.0.1:9/v1"
    header "Authorization" file="token" prefix="Bearer ""#,
        );
        let c = Config::parse(&text, dir.path()).unwrap();
        let s = http(&c);
        assert_eq!(s.headers[0].value, "Bearer s3cret");
        assert!(!format!("{:?}", s.headers[0]).contains("s3cret"));
    }

    #[test]
    fn a_missing_environment_variable_stops_the_load() {
        let text = BASE.replace(
            r#"base-url "http://127.0.0.1:9/v1""#,
            r#"base-url "http://127.0.0.1:9/v1"
    header "Authorization" env="ZENTINEL_MCP_TEST_SURELY_UNSET""#,
        );
        assert!(refused(&text).contains("ZENTINEL_MCP_TEST_SURELY_UNSET"));
    }

    #[test]
    fn path_slots_and_path_arguments_must_agree() {
        assert!(
            refused(&BASE.replace(r#"path "/items/{id}""#, r#"path "/items/{idx}""#))
                .contains("not a declared argument")
        );
        assert!(
            refused(&BASE.replace(r#"path "/items/{id}""#, r#"path "/items""#))
                .contains("has no `{id}`")
        );
        assert!(
            refused(&BASE.replace(r#"in="path" required=#true"#, r#"in="path""#))
                .contains("required=#true")
        );
        assert!(
            refused(&BASE.replace(r#"path "/items/{id}""#, r#"path "/items/{id}?x=1""#))
                .contains("query")
        );
    }

    #[test]
    fn body_arguments_need_a_method_with_a_body() {
        let text = BASE.replace(r#"in="query""#, r#"in="body""#);
        assert!(refused(&text).contains("POST, PUT or PATCH"));
        assert!(parse(&text.replace(r#"method "GET""#, r#"method "POST""#)).is_ok());
    }

    #[test]
    fn tools_must_name_a_declared_source_and_be_unique() {
        assert!(
            refused(&BASE.replace(r#"source="api" {"#, r#"source="other" {"#))
                .contains("not declared")
        );
        let twice = format!(
            "{BASE}\ntool \"get_item\" source=\"api\" {{\n description \"x\"\n method \"GET\"\n path \"/a\"\n}}"
        );
        assert!(refused(&twice).contains("more than once"));
    }

    #[test]
    fn tool_names_are_plain_ascii() {
        assert!(
            refused(&BASE.replace(r#"tool "get_item""#, r#"tool "get item""#))
                .contains("names are")
        );
    }

    #[test]
    fn slots_are_parsed_strictly() {
        assert_eq!(path_slots("/a/{x}/b/{y}").unwrap(), vec!["x", "y"]);
        assert!(path_slots("/a/{x").is_err());
        assert!(path_slots("/a/x}").is_err());
        assert!(path_slots("/a/{x}/{x}").is_err());
        assert!(path_slots("/a/{}").is_err());
    }

    const SQL: &str = r#"
server { listen "127.0.0.1:0" }
source "db" type="sql" {
    sqlite "shop.db"
}
tool "orders" source="db" {
    description "Orders of a customer."
    query "SELECT id FROM orders WHERE customer = :customer"
    argument "customer" type="integer" required=#true
}
"#;

    /// `SQL` against PostgreSQL, with `url` read from a file.
    fn postgres(url: &str, extra: &str) -> Result<tokio_postgres::Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("url"), format!("{url}\n")).unwrap();
        let text = SQL.replace(
            r#"sqlite "shop.db""#,
            &format!("postgres file=\"url\"\n{extra}"),
        );
        let c = Config::parse(&text, dir.path())?;
        match &c.sources["db"] {
            Source::Sql(SqlSource {
                database: Database::Postgres { connection, .. },
                ..
            }) => Ok((**connection).clone()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_sql_source_reads_back() {
        let sql = |c: &Config| match &c.sources["db"] {
            Source::Sql(s) => s.clone(),
            other => panic!("{other:?}"),
        };
        let c = Config::parse(SQL, Path::new("/etc/mcp")).unwrap();
        let s = sql(&c);
        assert!(
            matches!(&s.database, Database::Sqlite { path } if path == Path::new("/etc/mcp/shop.db"))
        );
        assert_eq!(
            (s.max_rows, s.max_response_bytes, s.max_concurrent),
            (100, 1024 * 1024, 8)
        );
        let Action::Query(q) = &c.tools[0].action else {
            panic!("{:?}", c.tools[0])
        };
        assert_eq!(q.sql, "SELECT id FROM orders WHERE customer = ?1");
        assert_eq!(q.parameters, ["customer"]);

        let c = parse(&SQL.replace(
            r#"sqlite "shop.db""#,
            "sqlite \"shop.db\"\n timeout-ms 7\n max-rows 8\n max-response-bytes 9\n max-concurrent 10",
        ))
        .unwrap();
        let s = sql(&c);
        assert_eq!(s.timeout, Duration::from_millis(7));
        assert_eq!(
            (s.max_rows, s.max_response_bytes, s.max_concurrent),
            (8, 9, 10)
        );
    }

    #[test]
    fn a_connection_url_comes_from_the_environment_or_a_file() {
        let text = SQL.replace(
            r#"sqlite "shop.db""#,
            r#"postgres "postgres://u:hunter2@h/d""#,
        );
        let e = refused(&text);
        assert!(e.contains("credential") && !e.contains("hunter2"), "{e}");

        let c = postgres("postgres://u:hunter2@db.example/d", "").unwrap();
        assert!(!format!("{c:?}").contains("hunter2"));
        let e = postgres("postgres://u:hunter2@h/d?hunter2=1", "")
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a valid") && !e.contains("hunter2"), "{e}");
        assert!(postgres("postgres:///d", "").is_err());
    }

    #[test]
    fn tls_is_required_off_this_machine_unless_disabled() {
        let mode = |url: &str| postgres(url, "").unwrap().get_ssl_mode();
        for (url, expected) in [
            ("postgres://u@db.example/d", SslMode::Require),
            ("postgres://u@10.0.0.1/d?sslmode=prefer", SslMode::Require),
            ("postgres://u@localhost,db.example/d", SslMode::Require),
            (
                "postgres://u@localhost/d?hostaddr=10.0.0.1",
                SslMode::Require,
            ),
            (
                "postgres://u@db.example/d?sslmode=disable",
                SslMode::Disable,
            ),
            ("postgres://u@localhost/d", SslMode::Disable),
            ("postgres://u@127.0.0.1/d", SslMode::Disable),
            ("postgres://u@localhost/d?sslmode=require", SslMode::Require),
        ] {
            assert_eq!(mode(url), expected, "{url}");
        }
        let e = postgres("postgres://u@localhost/d", "ca-file \"ca.pem\"").unwrap_err();
        assert!(e.to_string().contains("does not use TLS"), "{e}");
    }

    #[test]
    fn a_sql_source_names_one_database() {
        assert!(refused(&SQL.replace(r#"sqlite "shop.db""#, "")).contains("exactly one"));
        assert!(
            refused(&SQL.replace(r#"sqlite "shop.db""#, r#"sqlite "shop.db"; ca-file "x""#))
                .contains("goes with `postgres`")
        );
        assert!(refused(&SQL.replace("sqlite", "sqllite")).contains("sqllite"));
    }

    #[test]
    fn query_parameters_and_arguments_must_agree() {
        assert!(refused(&SQL.replace(":customer", ":custmer")).contains("not a declared argument"));
        assert!(refused(&SQL.replace(":customer", "1")).contains("has no `:customer`"));
        assert!(
            refused(&SQL.replace("SELECT id FROM orders WHERE", "DELETE FROM orders WHERE"))
                .contains("must be a SELECT")
        );
    }

    #[test]
    fn settings_of_the_other_source_type_are_refused() {
        assert!(refused(&SQL.replace("query \"", "path \"")).contains("http source"));
        assert!(
            refused(&SQL.replace("required=#true", "in=\"path\" required=#true"))
                .contains("http source")
        );
        assert!(
            refused(&BASE.replace(r#"method "GET""#, r#"query "SELECT 1""#)).contains("sql source")
        );
    }
}
