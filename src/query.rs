//! The SQL of a `sql` tool: finding its named parameters.
//!
//! A query is written with `:name` parameters and sent with numbered ones, so
//! that values are always bound and never part of the text. Finding them means
//! knowing what is *not* a parameter: string literals, quoted identifiers,
//! comments, PostgreSQL's `::type` casts and dollar quotes. Anything unclear is
//! an error when the configuration is loaded.
//!
//! This is not what keeps a query read-only. The database does that: a
//! read-only transaction on PostgreSQL, a read-only connection on SQLite.

/// The databases a query can be written for. Their literals differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    Sqlite,
}

/// A query ready to prepare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// The text, with `$1`, `$2` (PostgreSQL) or `?1`, `?2` (SQLite) for the
    /// parameters and without a trailing `;`.
    pub sql: String,
    /// The argument each number stands for, in order.
    pub parameters: Vec<String>,
}

fn word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Parse a query written with `:name` parameters.
pub fn parse(text: &str, dialect: Dialect) -> Result<Query, String> {
    let postgres = dialect == Dialect::Postgres;
    let mut sql = String::with_capacity(text.len());
    let mut parameters: Vec<String> = Vec::new();
    let mut first_word: Option<String> = None;
    let mut ended = false;
    let mut rest = text;

    while let Some(c) = rest.chars().next() {
        // Comments and white space may follow the final `;`; nothing else may.
        let trivia = if c.is_whitespace() {
            Some(c.len_utf8())
        } else if rest.starts_with("--") {
            Some(rest.find('\n').unwrap_or(rest.len()))
        } else if rest.starts_with("/*") {
            Some(block_comment(rest, postgres)?)
        } else {
            None
        };
        if let Some(n) = trivia {
            if !ended {
                sql.push_str(&rest[..n]);
            }
            rest = &rest[n..];
            continue;
        }
        if ended {
            return Err("only one statement is allowed".into());
        }

        let token = match c {
            ';' => {
                ended = true;
                rest = &rest[1..];
                continue;
            }
            '\'' => quoted(rest, '\'', false)?,
            '"' => quoted(rest, '"', false)?,
            '`' if !postgres => quoted(rest, '`', false)?,
            '[' if !postgres => rest.find(']').ok_or("`[` is not closed")? + 1,
            '$' if postgres => match dollar_quoted(rest)? {
                Some(n) => n,
                None => return Err("write parameters as `:name`, not `$1`".into()),
            },
            '?' | '$' | '@' if !postgres => {
                return Err(format!("write parameters as `:name`, not `{c}`"))
            }
            ':' if rest.starts_with("::") || rest.starts_with(":=") => 2,
            ':' => {
                let name: String = rest[1..].chars().take_while(|c| word_char(*c)).collect();
                if name.is_empty() {
                    1
                } else if name.starts_with(word_start) {
                    let index = match parameters.iter().position(|p| *p == name) {
                        Some(i) => i,
                        None => {
                            parameters.push(name.clone());
                            parameters.len() - 1
                        }
                    };
                    sql.push(if postgres { '$' } else { '?' });
                    sql.push_str(&(index + 1).to_string());
                    rest = &rest[1 + name.len()..];
                    continue;
                } else if postgres {
                    // An array slice, `a[1:2]`.
                    1
                } else {
                    return Err(format!("`:{name}` is not a parameter name"));
                }
            }
            c if word_char(c) => {
                // `$` continues a word, so `a$b$` opens no dollar quote.
                let n = rest
                    .find(|c| !(word_char(c) || c == '$'))
                    .unwrap_or(rest.len());
                let word = &rest[..n];
                first_word.get_or_insert_with(|| word.to_ascii_uppercase());
                if postgres && word.eq_ignore_ascii_case("e") && rest[n..].starts_with('\'') {
                    n + quoted(&rest[n..], '\'', true)?
                } else {
                    n
                }
            }
            c => c.len_utf8(),
        };
        sql.push_str(&rest[..token]);
        rest = &rest[token..];
    }

    match first_word.as_deref() {
        Some("SELECT" | "WITH" | "VALUES") => {}
        _ => return Err("the query must be a SELECT, WITH or VALUES statement".into()),
    }
    Ok(Query { sql, parameters })
}

/// The length of the quoted text `s` starts with. A doubled quote is part of
/// it, and so is a backslash escape where `backslash` is set.
fn quoted(s: &str, quote: char, backslash: bool) -> Result<usize, String> {
    let mut chars = s.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\\' && backslash {
            chars.next();
        } else if c == quote {
            if chars.peek().is_some_and(|(_, next)| *next == quote) {
                chars.next();
            } else {
                return Ok(i + 1);
            }
        }
    }
    Err(format!("{quote} is not closed"))
}

/// The length of the block comment `s` starts with. PostgreSQL's nest.
fn block_comment(s: &str, nested: bool) -> Result<usize, String> {
    let mut depth = 1;
    let mut at = 2;
    while depth > 0 {
        let close = s[at..].find("*/").ok_or("`/*` is not closed")?;
        match s[at..].find("/*") {
            Some(open) if nested && open < close => {
                depth += 1;
                at += open + 2;
            }
            _ => {
                depth -= 1;
                at += close + 2;
            }
        }
    }
    Ok(at)
}

/// The length of the `$tag$...$tag$` text `s` starts with, if it does.
fn dollar_quoted(s: &str) -> Result<Option<usize>, String> {
    let Some(end) = s[1..].find('$') else {
        return Ok(None);
    };
    let tag = &s[1..1 + end];
    if !(tag.is_empty() || tag.starts_with(word_start) && tag.chars().all(word_char)) {
        return Ok(None);
    }
    let delimiter = &s[..end + 2];
    let body = delimiter.len();
    let close = s[body..]
        .find(delimiter)
        .ok_or_else(|| format!("{delimiter} is not closed"))?;
    Ok(Some(body + close + delimiter.len()))
}

#[cfg(test)]
mod tests {
    use super::Dialect::{Postgres, Sqlite};
    use super::*;

    fn ok(text: &str, dialect: Dialect) -> (String, Vec<String>) {
        let q = parse(text, dialect).unwrap_or_else(|e| panic!("{text}: {e}"));
        (q.sql, q.parameters)
    }

    /// `text` has no parameters and is sent as written.
    fn untouched(text: &str, dialect: Dialect) {
        assert_eq!(ok(text, dialect), (text.to_string(), vec![]), "{text}");
    }

    #[test]
    fn parameters_are_numbered_and_a_repeated_one_keeps_its_number() {
        let text = "SELECT * FROM t WHERE a = :a AND (:b IS NULL OR b = :b) AND c > :a";
        let names = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            ok(text, Postgres),
            (
                "SELECT * FROM t WHERE a = $1 AND ($2 IS NULL OR b = $2) AND c > $1".into(),
                names.clone()
            )
        );
        assert_eq!(
            ok(text, Sqlite),
            (
                "SELECT * FROM t WHERE a = ?1 AND (?2 IS NULL OR b = ?2) AND c > ?1".into(),
                names
            )
        );
    }

    #[test]
    fn what_looks_like_a_parameter_inside_text_is_left_alone() {
        for d in [Postgres, Sqlite] {
            untouched("SELECT ':x', 'it''s :x', \"a:x\"\"b:x\" FROM t", d);
            untouched("SELECT 1 -- :x ; '\n + 2 /* :x ; ' */", d);
            untouched("SELECT 'é:x', 'ü'", d);
        }
        untouched("SELECT `a:x`, [b:x] FROM t", Sqlite);
        untouched("SELECT $$ :x ' $$, $q$ :x $$ $q$", Postgres);
        untouched(r"SELECT E'\':x', e'\\'", Postgres);
        untouched("SELECT 1 /* a /* b */ :x */", Postgres);
        untouched("SELECT a::int, f(b := 1), c[1:2], c[:] FROM t", Postgres);
        untouched("SELECT a$b$, j ? 'k', j @> '{}' FROM t", Postgres);
    }

    #[test]
    fn literals_end_where_the_database_ends_them() {
        // A backslash escapes only in an E'' string.
        assert_eq!(ok(r"SELECT '\', :x", Postgres).1, ["x"]);
        assert_eq!(ok(r"SELECT '\', :x", Sqlite).1, ["x"]);
        // SQLite comments do not nest.
        assert_eq!(ok("SELECT 1 /* a /* b */ + :x", Sqlite).1, ["x"]);
        // A cast of a parameter.
        assert_eq!(ok("SELECT :x::text", Postgres).0, "SELECT $1::text");
        // A word ending in e is not an E'' prefix.
        assert_eq!(ok(r"SELECT date'\', :x", Postgres).1, ["x"]);
    }

    #[test]
    fn only_one_statement_is_accepted() {
        for d in [Postgres, Sqlite] {
            assert_eq!(ok("SELECT 1; -- done\n", d).0, "SELECT 1");
            assert!(parse("SELECT 1; SELECT 2", d).is_err());
            assert!(parse("SELECT 1;;", d).is_err());
        }
    }

    #[test]
    fn only_queries_are_accepted() {
        for d in [Postgres, Sqlite] {
            for text in ["DELETE FROM t", "", "-- SELECT", "COMMIT", "PRAGMA x"] {
                assert!(parse(text, d).is_err(), "{text}");
            }
            for text in [
                "/* c */ select 1",
                "WITH a AS (SELECT 1) SELECT * FROM a",
                "VALUES (1)",
            ] {
                untouched(text, d);
            }
        }
    }

    #[test]
    fn other_parameter_styles_and_open_literals_are_refused() {
        for text in ["SELECT ?", "SELECT ?1", "SELECT $x", "SELECT @x"] {
            assert!(parse(text, Sqlite).unwrap_err().contains(":name"), "{text}");
        }
        assert!(parse("SELECT $1", Postgres).unwrap_err().contains(":name"));
        for text in ["SELECT 'a", "SELECT \"a", "SELECT /* a"] {
            for d in [Postgres, Sqlite] {
                assert!(parse(text, d).unwrap_err().contains("not closed"), "{text}");
            }
        }
        assert!(parse("SELECT $q$ a", Postgres).is_err());
        assert!(parse("SELECT [a", Sqlite).is_err());
    }
}
