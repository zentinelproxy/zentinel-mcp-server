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
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kdl::{KdlDocument, KdlNode, KdlValue};
use url::Url;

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
    pub method: Method,
    /// Path template under the source's base URL, with `{argument}` slots.
    pub path: String,
    pub arguments: Vec<Argument>,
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

/// Where in the HTTP request an argument goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Path,
    Query,
    Body,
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
        let mut tools: Vec<Tool> = Vec::new();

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
                "tool" => tools.push(parse_tool(node)?),
                other => return err(format!("unknown top-level node `{other}`")),
            }
        }

        let server = server.ok_or_else(|| ConfigError("a `server` block is required".into()))?;
        if tools.is_empty() {
            return err("no tools are declared");
        }
        let mut names = BTreeSet::new();
        for tool in &tools {
            if !names.insert(tool.name.as_str()) {
                return err(format!("tool \"{}\" is declared more than once", tool.name));
            }
            if !sources.contains_key(&tool.source) {
                return err(format!(
                    "tool \"{}\" names source \"{}\", which is not declared",
                    tool.name, tool.source
                ));
            }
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
        other => return err(format!("{what}: unknown type \"{other}\" (known: http)")),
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
        (None, Some(var), None) => {
            let v = std::env::var(&var).map_err(|_| {
                ConfigError(format!("{ctx}: environment variable {var} is not set"))
            })?;
            format!("{}{}", prefix.unwrap_or_default(), v)
        }
        (None, None, Some(path)) => {
            let path = resolve(base, &path);
            let v = std::fs::read_to_string(&path)
                .map_err(|e| ConfigError(format!("{ctx}: cannot read {}: {e}", path.display())))?;
            format!(
                "{}{}",
                prefix.unwrap_or_default(),
                v.trim_end_matches(['\r', '\n'])
            )
        }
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

fn parse_tool(node: &KdlNode) -> Result<Tool, ConfigError> {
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

    let mut description = None;
    let mut method = None;
    let mut path = None;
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
            "method" => {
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
            "path" => {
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
            "argument" => {
                let arg = parse_argument(&mut c, &what)?;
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
    for a in &arguments {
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

    Ok(Tool {
        name,
        description,
        source,
        method,
        path,
        arguments,
    })
}

fn parse_argument(c: &mut Reader, what: &str) -> Result<Argument, ConfigError> {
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

    fn refused(text: &str) -> String {
        parse(text).expect_err("should be refused").to_string()
    }

    #[test]
    fn a_complete_configuration_reads_back() {
        let c = parse(BASE).unwrap();
        assert_eq!(c.server.path, "/mcp");
        assert_eq!(c.server.max_request_bytes, 1024 * 1024);
        let Source::Http(s) = &c.sources["api"];
        assert_eq!(s.base_url.as_str(), "http://127.0.0.1:9/v1");
        assert_eq!(s.timeout, Duration::from_secs(10));
        let t = &c.tools[0];
        assert_eq!(t.name, "get_item");
        assert_eq!(t.method, Method::Get);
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
        let Source::Http(s) = &c.sources["api"];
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
        let Source::Http(s) = &c.sources["api"];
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
}
