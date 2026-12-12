//! The text a fingerprint hashes: a model's SQL with the whitespace between its tokens
//! collapsed, and nothing else touched.
//!
//! [`normalize_sql`] must never make two definitions that mean different things look
//! the same: a fingerprint that misses an edit misses a rebuild. So it changes only what
//! means the same in every SQL dialect it could meet, and keeps the rest as written:
//!
//! - a run of spaces, tabs and line breaks between two tokens becomes one space;
//! - quoted text (`'…'`, `"…"`) and comments are kept byte for byte, so `'a  b'` and
//!   `'a b'` are different strings, as they are to the warehouse;
//! - a line break that ends a `--` comment is kept, since the comment runs to it, and so
//!   is one between two quoted strings: PostgreSQL joins `'a'` and `'b'` into one
//!   string only when a line break separates them;
//! - from anything dialects read differently, the rest of the text is kept as written:
//!   a backslash or a doubled quote inside quotes, a triple quote, `$`, `` ` ``, `[`,
//!   `{`, `#`, `//`, a `--` not followed by whitespace, a comment inside a comment, a
//!   carriage return inside a `--` comment, `/*!`, Oracle's `q'…'`, and any control
//!   character but a tab or a line break.
//!
//! Keeping text as written is always safe, so normalizing never changes what the SQL
//! means; two definitions that normalize alike therefore mean the same thing. Leaving
//! text alone that could have been collapsed costs only a rebuild that was not needed.
//! Only ASCII spaces, tabs and line breaks count as whitespace: PostgreSQL reads a
//! no-break space as part of a name.

/// `sql` with the whitespace between its tokens collapsed: see the module docs.
pub fn normalize_sql(sql: &str) -> String {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    // Whitespace read and not yet written: whether it holds a line break.
    let mut gap: Option<bool> = None;
    let mut last = Last::Start;
    while i < b.len() {
        let c = b[i];
        // Where the token at `i` ends and what it is; `None` keeps the rest as written.
        let token = match c {
            b' ' | b'\t' | b'\n' | b'\r' => {
                gap = Some(gap == Some(true) || matches!(c, b'\n' | b'\r'));
                i += 1;
                continue;
            }
            b'\'' | b'"' => quoted(b, i).map(|end| (end, Last::Quote)),
            b'-' if b.get(i + 1) == Some(&b'-') => {
                line_comment(b, i).map(|end| (end, Last::LineComment))
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                block_comment(b, i).map(|end| (end, Last::Other))
            }
            b'/' if b.get(i + 1) == Some(&b'/') => None,
            b'`' | b'[' | b'$' | b'#' | b'\\' | b'{' | 0..=0x1f | 0x7f => None,
            _ => Some((plain(b, i), Last::Other)),
        };
        if let Some(newline) = gap.take() {
            if last != Last::Start {
                let keep =
                    last == Last::LineComment || last == Last::Quote && matches!(c, b'\'' | b'"');
                out.push(if newline && keep { '\n' } else { ' ' });
            }
        }
        let Some((end, kind)) = token else {
            out.push_str(&sql[i..]);
            return out;
        };
        out.push_str(&sql[i..end]);
        last = kind;
        i = end;
    }
    // A comment on the last line runs to the end of the text; whatever is put after the
    // model's SQL must not join it.
    if gap.is_some() && last == Last::LineComment {
        out.push('\n');
    }
    out
}

/// What was written last, which decides whether the line break of the whitespace after
/// it is kept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    Start,
    Quote,
    LineComment,
    Other,
}

/// The end of the quoted text starting at `i`, if every dialect reads it as running
/// there: no backslash, no doubled quote, no triple quote, closed.
fn quoted(b: &[u8], i: usize) -> Option<usize> {
    let q = b[i];
    // Oracle's `q'[…]'` closes at `]'`, not at the next quote.
    if q == b'\'' && i > 0 && matches!(b[i - 1], b'q' | b'Q') {
        return None;
    }
    let close = i + 1 + b[i + 1..].iter().position(|&c| c == q || c == b'\\')?;
    // A backslash escapes the quote after it in MySQL, BigQuery and Spark, and not in
    // PostgreSQL; a quote right after the closing one is a doubled quote, an escape in
    // most dialects and not in BigQuery, or the start of a triple quote, BigQuery's.
    if b[close] == b'\\' || b.get(close + 1) == Some(&q) {
        return None;
    }
    Some(close + 1)
}

/// The end of the `--` comment starting at `i`, before its line break.
fn line_comment(b: &[u8], i: usize) -> Option<usize> {
    // MySQL reads `--` as a comment only before whitespace: `1--1` is `1 - -1` there.
    if !matches!(b.get(i + 2), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        return None;
    }
    let newline = b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| i + p);
    let end = if newline < b.len() && b[newline - 1] == b'\r' {
        newline - 1
    } else {
        newline
    };
    // A carriage return ends a comment in PostgreSQL and not in MySQL.
    if b[i..end].contains(&b'\r') {
        return None;
    }
    Some(end)
}

/// The end of the `/* … */` comment starting at `i`, if every dialect ends it there.
fn block_comment(b: &[u8], i: usize) -> Option<usize> {
    // MySQL runs the SQL inside `/*! … */`, and MariaDB inside `/*M! … */`, whose
    // quoted text can hold `*/`.
    if b[i + 2..].starts_with(b"!") || b[i + 2..].starts_with(b"M!") {
        return None;
    }
    let close = i + 2 + b[i + 2..].windows(2).position(|w| w == b"*/")?;
    // PostgreSQL and Spark nest comments and MySQL does not, so a `/*` inside one ends
    // it in different places.
    if b[i + 2..close + 1].windows(2).any(|w| w == b"/*") {
        return None;
    }
    Some(close + 2)
}

/// The end of the run of ordinary bytes starting at `i`: up to the next byte that
/// could start whitespace, quoted text, a comment or text kept as written. Every such
/// byte is ASCII, so the run ends on a character boundary.
fn plain(b: &[u8], i: usize) -> usize {
    let stops = |c: u8| {
        matches!(
            c,
            b' ' | b'\t'
                | b'\n'
                | b'\r'
                | b'\''
                | b'"'
                | b'-'
                | b'/'
                | b'`'
                | b'['
                | b'$'
                | b'#'
                | b'\\'
                | b'{'
        ) || c < 0x20
            || c == 0x7f
    };
    i + 1
        + b[i + 1..]
            .iter()
            .position(|&c| stops(c))
            .unwrap_or(b.len() - i - 1)
}

#[cfg(test)]
mod tests {
    use super::normalize_sql as n;

    #[test]
    fn whitespace_between_tokens_collapses() {
        assert_eq!(
            n("  select   1\tas x\n\n from  t \n"),
            "select 1 as x from t"
        );
        assert_eq!(n("select a,\r\n  b\r\nfrom t"), "select a, b from t");
        assert_eq!(n(""), "");
        assert_eq!(n(" \n\t "), "");
    }

    #[test]
    fn quoted_text_is_kept_as_written() {
        assert_eq!(
            n("select 'a  b',  \"c\td\"  from t"),
            "select 'a  b', \"c\td\" from t"
        );
        assert_ne!(n("select 'a  b'"), n("select 'a b'"));
        assert_ne!(n("select 'a\tb'"), n("select 'a b'"));
        assert_ne!(n("select \"a  b\" from t"), n("select \"a b\" from t"));
        assert_eq!(
            n("select coalesce(a,  '')  from t"),
            "select coalesce(a, '') from t"
        );
        assert_eq!(n("select 'é  ü'  as x"), "select 'é  ü' as x");
    }

    #[test]
    fn comments_are_kept_and_a_line_comment_keeps_its_line_break() {
        // The line break ends the comment: `, 2` is a second column, not commented out.
        assert_eq!(n("select 1  -- one\n  , 2"), "select 1 -- one\n, 2");
        assert_ne!(n("select 1 -- c\n, 2"), n("select 1 -- c , 2"));
        assert_eq!(n("select 1 -- c\r\n, 2"), "select 1 -- c\n, 2");
        assert_eq!(
            n("-- head\n\nselect 1  -- tail\n"),
            "-- head\nselect 1 -- tail\n"
        );
        assert_eq!(n("select 1 --\nfrom t"), "select 1 --\nfrom t");
        assert_eq!(n("select /* a  b */  1"), "select /* a  b */ 1");
        assert_eq!(
            n("select 1 -- it's\n, 'x  y'"),
            "select 1 -- it's\n, 'x  y'"
        );
    }

    #[test]
    fn a_line_break_between_two_strings_is_kept() {
        // PostgreSQL reads the first as 'ab'; the second is a syntax error there.
        assert_eq!(n("select 'a'\n   'b'"), "select 'a'\n'b'");
        assert_ne!(n("select 'a'\n'b'"), n("select 'a' 'b'"));
        assert_eq!(n("select 'a' -- c\n 'b'"), "select 'a' -- c\n'b'");
        // Anywhere else a line break is only a space.
        assert_eq!(n("where a = 'x'\n  and b = 1"), "where a = 'x' and b = 1");
    }

    #[test]
    fn what_dialects_read_differently_is_kept_as_written_from_there_on() {
        for (sql, kept) in [
            ("select  $$a  b$$  as x", "select $$a  b$$  as x"),
            ("select  'a\\'  b'  as x", "select 'a\\'  b'  as x"),
            ("select  'it''s  ok'  as x", "select 'it''s  ok'  as x"),
            ("select  '''a  b'''  as x", "select '''a  b'''  as x"),
            ("select  q'[a'  b]'  as x", "select q'[a'  b]'  as x"),
            ("select  `a  b`  from t", "select `a  b`  from t"),
            ("select  [a  b]  from t", "select [a  b]  from t"),
            ("select  {{ a }}  from t", "select {{ a }}  from t"),
            ("select  1  #  c", "select 1 #  c"),
            ("select  4  //  2", "select 4 //  2"),
            ("select  1--1  ,  2", "select 1--1  ,  2"),
            (
                "select  /* a /* b */  ' c  d' */  1",
                "select /* a /* b */  ' c  d' */  1",
            ),
            ("select  /*! 'x */  y' */  1", "select /*! 'x */  y' */  1"),
            ("select  1  -- a\rb  ,  2", "select 1 -- a\rb  ,  2"),
            ("select  1\u{c}  as  x", "select 1\u{c}  as  x"),
            ("select  'open  quote", "select 'open  quote"),
            ("select  /* open  comment", "select /* open  comment"),
        ] {
            assert_eq!(n(sql), kept, "{sql:?}");
        }
    }

    #[test]
    fn only_ascii_whitespace_collapses() {
        // PostgreSQL reads a no-break space as part of a name.
        assert_ne!(n("select a\u{a0}b from t"), n("select a b from t"));
        assert_eq!(n("select  caf\u{e9}  from t"), "select caf\u{e9} from t");
    }

    /// Normalizing twice is normalizing once, on text built from every byte the
    /// scanner treats specially, and it never panics.
    #[test]
    fn normalizing_is_idempotent() {
        let pieces = [
            " ", "\t", "\n", "\r", "\r\n", "'", "\"", "-", "--", "/", "*", "/*", "*/", "$", "\\",
            "[", "`", "{", "#", "q", "a", "é", "\u{a0}", "!", "M", "\u{c}",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..20_000 {
            let mut sql = String::new();
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let mut s = seed;
            for _ in 0..(seed % 24) {
                sql.push_str(pieces[(s % pieces.len() as u64) as usize]);
                s = s.rotate_right(5).wrapping_mul(0x2545_f491_4f6c_dd1d);
            }
            let once = n(&sql);
            assert_eq!(n(&once), once, "{sql:?}");
        }
    }
}
