//! Lexical gate for the read path (`Engine::query`).
//!
//! The port has no read-only statement API, and turso prepares only the
//! first statement of a string: anything after a `;` is dropped without an
//! error. This gate is therefore what keeps `query()` read-only and to one
//! statement. It does not parse SQL. It skips whitespace, comments and
//! quoted text the way the SQL tokenizer does, then requires this shape:
//!
//! ```text
//! [WITH [RECURSIVE] name [(cols)] AS [NOT] [MATERIALIZED] (..) [, ..]]
//! SELECT .. | VALUES ..      one statement
//! [;]                        optional; only whitespace and comments may
//!                            follow it
//! ```
//!
//! A `WITH` passes only when it leads a SELECT or VALUES: a CTE can also
//! front INSERT, UPDATE, DELETE and REPLACE, which must not get through.

/// What is left of the text outside parentheses: enough to see the
/// statement head and every `;`.
#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Bare word (identifier or keyword), upper-cased.
    Word(String),
    /// A balanced `(...)` section.
    Group,
    Comma,
    Semi,
}

const ONLY: &str = "query() is SELECT-only";

fn reject(why: &str) -> String {
    if why.is_empty() {
        ONLY.to_owned()
    } else {
        format!("{ONLY}: {why}")
    }
}

/// Index just past a quoted token. `q` is `'`, `"` or `` ` ``; a doubled
/// `q` inside the text stands for `q` itself.
fn quoted_end(b: &[u8], mut i: usize, q: u8) -> Result<usize, &'static str> {
    i += 1;
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return Ok(i + 1);
        }
        i += 1;
    }
    Err("unterminated quoted text")
}

fn is_word_byte(b: u8) -> bool {
    matches!(b, b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | 0x80..=0xff)
}

fn lex(sql: &str) -> Result<Vec<Tok>, &'static str> {
    let b = sql.as_bytes();
    let mut toks = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            // the SQL tokenizer's whitespace set
            b' ' | b'\t' | b'\n' | 0x0c | b'\r' => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                // an unterminated block comment runs to the end of the input
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            b'\'' | b'"' | b'`' => i = quoted_end(b, i, b[i])?,
            b'[' => {
                i += 1;
                while i < b.len() && b[i] != b']' {
                    i += 1;
                }
                if i == b.len() {
                    return Err("unterminated [identifier]");
                }
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.checked_sub(1).ok_or("unbalanced parentheses")?;
                i += 1;
                if depth == 0 {
                    toks.push(Tok::Group);
                }
            }
            b';' => {
                toks.push(Tok::Semi);
                i += 1;
            }
            b',' if depth == 0 => {
                toks.push(Tok::Comma);
                i += 1;
            }
            c if is_word_byte(c) => {
                let start = i;
                i += 1;
                while i < b.len() && is_word_byte(b[i]) {
                    i += 1;
                }
                if depth == 0 {
                    toks.push(Tok::Word(sql[start..i].to_ascii_uppercase()));
                }
            }
            _ => i += 1,
        }
    }
    if depth != 0 {
        return Err("unbalanced parentheses");
    }
    Ok(toks)
}

/// Index just past one CTE definition, `name [(column list)] AS [NOT]
/// [MATERIALIZED] (body)`, counting from `i`; None when the text is not
/// shaped like one.
fn past_cte(toks: &[Tok], mut i: usize) -> Option<usize> {
    let word = |i: usize| match toks.get(i) {
        Some(Tok::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    if !matches!(word(i), Some(w) if w != "AS") {
        return None;
    }
    i += 1;
    if toks.get(i) == Some(&Tok::Group) {
        i += 1;
    }
    if word(i) != Some("AS") {
        return None;
    }
    i += 1;
    if word(i) == Some("NOT") {
        i += 1;
    }
    if word(i) == Some("MATERIALIZED") {
        i += 1;
    }
    (toks.get(i) == Some(&Tok::Group)).then_some(i + 1)
}

/// Accept exactly one read statement: `SELECT` or `VALUES`, bare or behind
/// a `WITH` clause, with at most one trailing `;`.
pub(crate) fn check(sql: &str) -> Result<(), String> {
    let toks = lex(sql).map_err(reject)?;
    let word = |i: usize| match toks.get(i) {
        Some(Tok::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    let is = |i: usize, kw: &str| word(i) == Some(kw);

    let body = if is(0, "SELECT") || is(0, "VALUES") {
        1
    } else if is(0, "WITH") {
        let mut i = if is(1, "RECURSIVE") { 2 } else { 1 };
        loop {
            i = past_cte(&toks, i).ok_or_else(|| reject("malformed WITH clause"))?;
            if toks.get(i) == Some(&Tok::Comma) {
                i += 1;
                continue;
            }
            break;
        }
        if !(is(i, "SELECT") || is(i, "VALUES")) {
            return Err(reject("a WITH clause must lead a SELECT or VALUES"));
        }
        i + 1
    } else {
        return Err(reject(""));
    };

    if let Some(p) = toks[body..].iter().position(|t| *t == Tok::Semi) {
        if body + p + 1 != toks.len() {
            return Err(reject("one statement per query"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check;

    fn ok(sql: &str) {
        check(sql).unwrap_or_else(|e| panic!("{sql:?} should pass: {e}"));
    }

    fn refused(sql: &str) -> String {
        let e = check(sql).expect_err(&format!("{sql:?} should be refused"));
        assert!(e.starts_with("query() is SELECT-only"), "{sql:?}: {e}");
        e
    }

    #[test]
    fn accepts_single_read_statements() {
        for sql in [
            "SELECT 1",
            "select * from t",
            "  SELECT\t1\n ",
            "SeLeCt 1;",
            "SELECT 1 ; -- trailing comment\n",
            "SELECT 1; /* trailing block */",
            "-- lead comment\nSELECT 1",
            "/* lead block */ SELECT 1",
            "VALUES (1), (2)",
            "VALUES (1);",
            "SELECT 1 /* unterminated block comment",
            "SELECT -1, 1e5, 0x1F, x'4142', .5",
            "SELECT 1--2",
            "SELECT 1 - -2",
            "SELECT café FROM naïve",
        ] {
            ok(sql);
        }
    }

    #[test]
    fn quoted_text_hides_semicolons_and_marks() {
        for sql in [
            "SELECT ';' AS s",
            "SELECT 'it''s ; fine'",
            "SELECT \"a;b\", [c;d], `e;f` FROM t",
            "SELECT 'a/*not a comment*/b', 'x--not a comment' FROM t",
            "WITH x AS (SELECT ')' AS q) SELECT q FROM x",
            "WITH x AS (SELECT '(' AS q) SELECT q FROM x",
            "SELECT 'unterminated /* comment */' AS q",
            "SELECT \"-- still text\" AS q",
        ] {
            ok(sql);
        }
    }

    #[test]
    fn accepts_a_with_clause_leading_a_read() {
        for sql in [
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x;",
            "with x as (select 1) select * from x",
            "WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM x WHERE n < 3) SELECT n FROM x",
            "WITH x AS NOT MATERIALIZED (SELECT 1), y AS MATERIALIZED (SELECT 2) SELECT * FROM x, y",
            "WITH x(a, b) AS (SELECT 1, 2) VALUES ((SELECT a FROM x))",
            "WITH x AS (SELECT 1) -- why\nSELECT * FROM x",
        ] {
            ok(sql);
        }
    }

    #[test]
    fn refuses_every_other_statement() {
        for sql in [
            "",
            "   ",
            "-- only a comment",
            "/* only a block */",
            "DELETE FROM t",
            "  delete from t",
            "DELETE FROM t;",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DROP TABLE t",
            "REPLACE INTO t VALUES (1)",
            "CREATE TABLE t(a)",
            "ALTER TABLE t ADD COLUMN b",
            "PRAGMA journal_mode",
            "EXPLAIN SELECT 1",
            "VACUUM",
            "ATTACH DATABASE ':memory:' AS m",
            "BEGIN",
            "COMMIT",
            "selectx from t",
            "SELECTED 1",
            "(SELECT 1)",
            "(WITH x AS (SELECT 1) SELECT * FROM x)",
            ";SELECT 1",
        ] {
            refused(sql);
        }
        assert_eq!(refused("DELETE FROM t"), "query() is SELECT-only");
    }

    #[test]
    fn refuses_more_than_one_statement() {
        for sql in [
            "SELECT 1; SELECT 2",
            "SELECT 1;DELETE FROM t",
            "SELECT 1; -- gap\nDELETE FROM t",
            "SELECT 1; /* gap */ DELETE FROM t",
            "SELECT 1;;",
            "SELECT 1;; -- x",
            "SELECT 1; -- ; DELETE FROM t\n; SELECT 2",
            "WITH x AS (SELECT 1) SELECT 2; SELECT 3",
            "VALUES (1); VALUES (2)",
            "SELECT 1; VACUUM",
        ] {
            assert!(refused(sql).ends_with("one statement per query"), "{sql:?}");
        }
        // a `;` inside a CTE body breaks the clause shape first
        let e = refused("WITH x AS (SELECT 1; DELETE FROM t) SELECT 2");
        assert!(e.ends_with("malformed WITH clause"), "{e}");
    }

    #[test]
    fn refuses_a_with_clause_leading_a_write() {
        for sql in [
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "WITH x AS (SELECT 1), y AS (SELECT 2) UPDATE t SET a = 1",
            "WITH x AS (SELECT 1) REPLACE INTO t VALUES (1)",
            "WITH x AS (SELECT 1) PRAGMA journal_mode",
            "WITH x AS (SELECT 1) VACUUM INTO '/tmp/x.db'",
            "WITH RECURSIVE x(n) AS (SELECT 1) DELETE FROM t",
        ] {
            assert!(
                refused(sql).ends_with("a WITH clause must lead a SELECT or VALUES"),
                "{sql:?}"
            );
        }
    }

    #[test]
    fn refuses_malformed_text() {
        for sql in [
            "WITH x AS SELECT 1 SELECT 2",
            "WITH x (SELECT 1) SELECT 2",
            "WITH x AS (SELECT 1), SELECT 2",
            "WITH AS (SELECT 1) SELECT 2",
            "WITH x AS (SELECT 1),",
            "WITH (SELECT 1) SELECT 2",
            "WITH RECURSIVE (SELECT 1) SELECT 2",
        ] {
            assert!(refused(sql).ends_with("malformed WITH clause"), "{sql:?}");
        }
    }

    #[test]
    fn refuses_unterminated_or_unbalanced_text() {
        for sql in [
            "SELECT 'unterminated",
            "SELECT \"unterminated",
            "SELECT `unterminated",
            "SELECT [unterminated",
            "SELECT (1",
            "SELECT 1)",
            "SELECT (1))",
            "SELECT 'a' FROM t WHERE x = '",
            "WITH x AS (SELECT 1",
        ] {
            let e = refused(sql);
            assert!(
                e.ends_with("unterminated quoted text")
                    || e.ends_with("unterminated [identifier]")
                    || e.ends_with("unbalanced parentheses"),
                "{sql:?}: {e}"
            );
        }
    }

    #[test]
    fn a_semicolon_in_a_string_is_not_a_boundary() {
        check("SELECT 'a;b' AS s, \"c;d\" AS t").expect("quoted semicolons are text");
        check("SELECT a FROM t WHERE b = ';' AND c = 2;").expect("one trailing semicolon");
    }
}
