//! Reads an INSERT: over HTTP the client asks for the columns itself.

use crate::error::{Error, Result};

/// What an INSERT without its data says.
#[derive(Debug, PartialEq)]
pub(super) struct InsertSql {
    /// The table, or the call of a table function, as in the query.
    pub table: String,
    /// `None` for all.
    pub columns: Option<Vec<String>>,
    /// The query for data in `Native`.
    pub sql: String,
}

fn usage<T>(m: impl Into<String>) -> Result<T> {
    Err(Error::Usage(m.into()))
}

/// Whether the effect of `sql` would end with its request, as there is no
/// session: `SET`, `USE` or `CREATE TEMPORARY`.
pub(super) fn needs_session(sql: &str) -> bool {
    let mut t = Tokens::new(sql);
    if t.word("SET") || t.word("USE") {
        return true;
    }
    if !t.word("CREATE") {
        return false;
    }
    if t.word("OR") {
        t.word("REPLACE");
    }
    t.word("TEMPORARY")
}

/// Reads a query such as `INSERT INTO t (a, b) SETTINGS c = 1 VALUES`.
pub(super) fn parse_insert(sql: &str) -> Result<InsertSql> {
    let mut t = Tokens::new(sql);
    if !t.word("INSERT") {
        return usage("the statement is not an INSERT; use exec() or select()");
    }
    t.word("INTO");
    t.word("TABLE");
    let function = t.word("FUNCTION");
    let start = t.start;
    if !t.name() {
        return usage("the INSERT has no table");
    }
    if function && t.token == "(" {
        t.parentheses();
    }
    let table = sql[start..t.last_end].to_string();
    let columns = if t.token == "(" { t.columns()? } else { None };
    let mut end = t.last_end;
    while !t.token.is_empty() {
        if t.token == "(" {
            t.parentheses();
        } else if t.token == "{" {
            // A parameter, whose name can be any word.
            while !matches!(t.token, "" | "}") {
                t.next();
            }
            t.next();
        } else if t.word("VALUES") {
            t.end("the INSERT has its data in the query; use exec()")?;
            break;
        } else if t.word("FORMAT") {
            if !t.word("NATIVE") {
                return usage(format!(
                    "over HTTP an insert has FORMAT Native, not `{}`",
                    t.token
                ));
            }
            t.end("the INSERT has its data in the query; use exec()")?;
            break;
        } else if ["SELECT", "WITH", "FROM", "WATCH"].iter().any(|w| t.is(w)) {
            return usage("statement does not accept data; use exec()");
        } else if t.token == ";" {
            t.end("there is more than one statement")?;
            break;
        } else {
            t.next();
        }
        end = t.last_end;
    }
    Ok(InsertSql {
        table,
        columns,
        sql: format!("{}\nFORMAT Native", &sql[..end]),
    })
}

/// The statement is an INSERT, also after a WITH: its first INSERT or SELECT
/// outside parentheses is INSERT.
pub(in crate::client) fn inserts(sql: &str) -> bool {
    let mut t = Tokens::new(sql);
    if !t.is("INSERT") && !t.is("WITH") {
        return false;
    }
    // `insert` can be a name in a WITH: the keyword comes after a whole item.
    let mut item = true;
    while !t.token.is_empty() && !t.is("SELECT") {
        if item && t.is("INSERT") {
            return true;
        }
        if t.token == "(" {
            t.parentheses();
            item = true;
        } else {
            item = !t.is("WITH")
                && !t.is("AS")
                && (t.token.starts_with(is_word) || quoted(t.token) > 0);
            t.next();
        }
    }
    false
}

/// The tokens of a query: words, names and strings with their quotes, and
/// single characters.
struct Tokens<'a> {
    sql: &'a str,
    /// The current one; empty at the end.
    token: &'a str,
    start: usize,
    /// Where the one before ends.
    last_end: usize,
}

impl<'a> Tokens<'a> {
    fn new(sql: &'a str) -> Self {
        let mut t = Tokens {
            sql,
            token: "",
            start: 0,
            last_end: 0,
        };
        t.next();
        t
    }

    fn next(&mut self) {
        self.last_end = self.start + self.token.len();
        let mut rest = &self.sql[self.last_end..];
        loop {
            rest = rest.trim_start();
            match comment(rest) {
                0 => break,
                n => rest = &rest[n..],
            }
        }
        self.start = self.sql.len() - rest.len();
        let words = rest.len() - rest.trim_start_matches(is_word).len();
        let len = match (quoted(rest), words) {
            (0, 0) => rest.chars().next().map_or(0, char::len_utf8),
            (0, n) | (n, _) => n,
        };
        self.token = &rest[..len];
    }

    fn is(&self, word: &str) -> bool {
        self.token.eq_ignore_ascii_case(word)
    }

    /// Reads the token if it is `word`.
    fn word(&mut self, word: &str) -> bool {
        let is = self.is(word);
        if is {
            self.next();
        }
        is
    }

    /// Reads a `;`, after which nothing may come.
    fn end(&mut self, otherwise: &str) -> Result<()> {
        self.word(";");
        if self.token.is_empty() {
            Ok(())
        } else {
            usage(otherwise)
        }
    }

    /// Reads a name such as `db.t` or `{t:Identifier}`; `false` if there is none.
    fn name(&mut self) -> bool {
        let mut any = false;
        loop {
            if self.token == "{" {
                while !matches!(self.token, "" | "}") {
                    self.next();
                }
            } else if !self
                .token
                .starts_with(|c| matches!(c, '"' | '`') || is_word(c))
            {
                return any;
            }
            any = true;
            self.next();
            if self.token != "." {
                return true;
            }
            self.next();
        }
    }

    /// Reads up to the end of the parentheses that the token opens.
    fn parentheses(&mut self) {
        let mut depth = 0;
        while !self.token.is_empty() {
            match self.token {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            self.next();
            if depth == 0 {
                return;
            }
        }
    }

    /// Reads a list of columns; `None` for `(*)`.
    fn columns(&mut self) -> Result<Option<Vec<String>>> {
        let mut columns = Vec::new();
        loop {
            self.next();
            if self.token == "*" && columns.is_empty() {
                self.next();
                if self.word(")") {
                    return Ok(None);
                }
            }
            let start = self.start;
            if self.token == "{" || !self.name() {
                return usage(format!(
                    "over HTTP the columns of an INSERT have to be names: `{}` is not",
                    self.token
                ));
            }
            columns.push(unquote(&self.sql[start..self.last_end])?);
            match self.token {
                ")" => {
                    self.next();
                    return Ok(Some(columns));
                }
                "," => {}
                t => {
                    return usage(format!(
                        "over HTTP the columns of an INSERT have to be names: `{t}` is not"
                    ));
                }
            }
        }
    }
}

/// The name that the server has for one in a query, such as ``a.`b` ``.
fn unquote(name: &str) -> Result<String> {
    let mut t = Tokens::new(name);
    let mut out = String::new();
    while !t.token.is_empty() {
        match t.token.chars().next() {
            Some(q @ ('`' | '"')) => {
                let text = &t.token[1..];
                let text = text.strip_suffix(q).unwrap_or(text);
                if text.contains('\\') {
                    return usage(format!(
                        "over HTTP a column of an INSERT can't have a backslash: {}",
                        t.token
                    ));
                }
                out += &text.replace(&format!("{q}{q}"), &q.to_string());
            }
            _ => out += t.token,
        }
        t.next();
    }
    Ok(out)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

/// The length of the comment that `sql` starts with, or 0.
fn comment(sql: &str) -> usize {
    if sql.starts_with("/*") {
        // They can be in each other.
        let (b, mut depth, mut i) = (sql.as_bytes(), 0, 0);
        while i + 1 < b.len() {
            match &b[i..i + 2] {
                b"/*" => depth += 1,
                b"*/" => depth -= 1,
                _ => {
                    i += 1;
                    continue;
                }
            }
            i += 2;
            if depth == 0 {
                return i;
            }
        }
        sql.len()
    } else if ["--", "//", "# ", "#!"].iter().any(|s| sql.starts_with(s)) {
        sql.find('\n').map_or(sql.len(), |i| i + 1)
    } else {
        0
    }
}

/// The length of the string or the quoted name that `sql` starts with, or 0.
fn quoted(sql: &str) -> usize {
    let b = sql.as_bytes();
    let Some(&quote) = b.first() else { return 0 };
    if quote == b'$' {
        // $tag$text$tag$
        let Some(n) = sql[1..].find('$') else {
            return 0;
        };
        let (tag, rest) = sql.split_at(n + 2);
        return rest.find(tag).map_or(0, |n| n + 2 * tag.len());
    }
    if !matches!(quote, b'\'' | b'"' | b'`') {
        return 0;
    }
    let mut i = 1;
    while i < b.len() {
        if b[i] == b'\\' || (b[i] == quote && b.get(i + 1) == Some(&quote)) {
            i += 2;
        } else if b[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    sql.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts() {
        for (sql, table, columns, sent) in [
            ("INSERT INTO t", "t", None, "INSERT INTO t"),
            (
                "insert into db . `t` values;",
                "db . `t`",
                None,
                "insert into db . `t`",
            ),
            ("INSERT INTO t (*) VALUES", "t", None, "INSERT INTO t (*)"),
            (
                "/* INSERT /* */ */ INSERT INTO # x\n t (\n\"it`s\" -- VALUES )\n, a.`b``c`) FORMAT native ; ",
                "t",
                Some(vec!["it`s", "a.b`c"]),
                "/* INSERT /* */ */ INSERT INTO # x\n t (\n\"it`s\" -- VALUES )\n, a.`b``c`)",
            ),
            (
                "INSERT INTO TABLE t (`VALUES`)SETTINGS a = 1, b = 'VALUES (1)', c = {values:String} -- end",
                "t",
                Some(vec!["VALUES"]),
                "INSERT INTO TABLE t (`VALUES`)SETTINGS a = 1, b = 'VALUES (1)', c = {values:String}",
            ),
            (
                "INSERT INTO FUNCTION null('n UInt64, (') VALUES",
                "null('n UInt64, (')",
                None,
                "INSERT INTO FUNCTION null('n UInt64, (')",
            ),
            (
                "INSERT INTO {t:Identifier} (a) VALUES",
                "{t:Identifier}",
                Some(vec!["a"]),
                "INSERT INTO {t:Identifier} (a)",
            ),
        ] {
            let want = InsertSql {
                table: table.into(),
                columns: columns.map(|c| c.into_iter().map(String::from).collect()),
                sql: format!("{sent}\nFORMAT Native"),
            };
            assert_eq!(parse_insert(sql).unwrap(), want, "{sql}");
        }
    }

    #[test]
    fn statements_that_insert() {
        for (sql, is) in [
            ("insert into t values (1)", true),
            ("/* c */ WITH 1 AS x INSERT INTO t SELECT x", true),
            ("WITH a AS (SELECT 1) SELECT * FROM a", false),
            ("SELECT 'INSERT'", false),
            ("WITH a AS (SELECT 1) INSERT INTO t SELECT 1", true),
            ("/* a /* b */ c */ INSERT INTO t SELECT 1", true),
            ("WITH 1 AS insert SELECT insert", false),
            ("WITH insert AS (SELECT 1) SELECT 1", false),
            ("WITH 1 AS a, insert AS b SELECT 1", false),
            ("WITH 'INSERT' AS x SELECT x", false),
            ("", false),
        ] {
            assert_eq!(super::inserts(sql), is, "{sql}");
        }
    }

    #[test]
    fn not_inserts_of_data() {
        for sql in [
            "",
            "SELECT 1",
            "INSERT INTO",
            "INSERT INTO t VALUES (1)",
            "INSERT INTO t SELECT 1",
            "INSERT INTO t (a) SELECT 1",
            "INSERT INTO t FORMAT CSV",
            "INSERT INTO t FORMAT",
            "INSERT INTO t FORMAT Native x",
            "INSERT INTO t (a + 1) VALUES",
            "INSERT INTO t (* EXCEPT(a)) VALUES",
            "INSERT INTO t (a",
            "INSERT INTO t (",
            "INSERT INTO t VALUES; SELECT 1",
            "INSERT INTO t; SELECT 1",
            "INSERT INTO t FROM INFILE 'a' FORMAT Native",
            "WITH 1 AS a INSERT INTO t VALUES",
            "INSERT INTO t (`a\\n`) VALUES",
            "INSERT INTO t ({c:Identifier}) VALUES",
        ] {
            let e = parse_insert(sql).unwrap_err();
            assert!(matches!(e, Error::Usage(_)), "{sql}: {e:?}");
        }
    }

    #[test]
    fn sessions() {
        for sql in [
            "SET a = 1",
            "/* x */ use db",
            "CREATE TEMPORARY TABLE t (a UInt8)",
            "CREATE OR REPLACE TEMPORARY TABLE t (a UInt8)",
        ] {
            assert!(needs_session(sql), "{sql}");
        }
        for sql in [
            "",
            "SELECT 1",
            "CREATE TABLE temporary (a UInt8)",
            "SETTINGS",
        ] {
            assert!(!needs_session(sql), "{sql}");
        }
    }
}
