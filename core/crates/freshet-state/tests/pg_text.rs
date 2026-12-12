//! The text fingerprint's normalization, checked against PostgreSQL.
//!
//! A text fingerprint hashes a model's SQL as [`normalize_sql`] writes it, so two
//! definitions that normalize alike are one to the planner. That is sound only if
//! normalizing never changes what the SQL means. This builds queries that put
//! whitespace where it matters — inside strings and quoted names, in and after
//! comments, between two strings PostgreSQL joins — and asks PostgreSQL for each as
//! written and as normalized: the same columns and rows, or an error both ways.
//!
//! It also checks that the queries can catch the mistake it guards against: the
//! normalization releases before 0.4.0 used, which collapsed whitespace inside strings
//! too, must change what at least one of them means.
//!
//! ```sh
//! FRESHET_PG_URL=postgresql://postgres@127.0.0.1:5432/postgres \
//!   cargo test -p freshet-state --test pg_text -- --ignored
//! ```
//!
//! It needs `psql` on `PATH`. `FRESHET_TEXT_ORACLE_CASES` sets how many queries
//! (500); they are seeded, so a failure reproduces.

use std::process::Command;

use freshet_state::normalize_sql;

/// What PostgreSQL answers for `sql`: its output, header included, or `None` for an
/// error, whose message quotes the query and so differs however alike they are.
fn run(url: &str, sql: &str) -> Option<String> {
    let out = Command::new("psql")
        .args([url, "-X", "-A", "-q", "-v", "ON_ERROR_STOP=1", "-c", sql])
        .output()
        .expect("psql runs");
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A seeded generator, so a failing query reproduces.
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[(self.next() % from.len() as u64) as usize]
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

const GAPS: &[&str] = &[" ", "  ", "\t", "\n", " \n ", "\r\n", "\n\n"];
const VALUES: &[&str] = &[
    "'a  b'",
    "'a b'",
    "'a\tb'",
    "''",
    "'x'",
    "E'a\\'  b'",
    "$$ p  q $$",
    "$t$r  s$t$",
    "'it''s  ok'",
    "'a' \n 'b'",
    "'a'\n'b'",
    "'a'  'b'",
    "1",
];
const COMMENTS: &[&str] = &[
    "-- c\n",
    "--\n",
    "/* c  d */",
    "/* 'q  r' */",
    "-- it's\n",
    "/* /* n */ 'm  n' */",
];
const NAMES: &[&str] = &["\"a  b\"", "\"a b\"", "x", "X"];

/// One `select` of one to three items, with whitespace and comments between and
/// inside them.
fn query(d: &mut Draw) -> String {
    let mut sql = String::from("select");
    let items = 1 + d.next() % 3;
    for i in 0..items {
        sql.push_str(d.pick(GAPS));
        if d.chance(40) {
            sql.push_str(d.pick(COMMENTS));
            sql.push_str(d.pick(GAPS));
        }
        sql.push_str(d.pick(VALUES));
        if d.chance(50) {
            for part in [d.pick(GAPS), "as", d.pick(GAPS), d.pick(NAMES)] {
                sql.push_str(part);
            }
        }
        if i + 1 < items {
            sql.push(',');
        }
    }
    if d.chance(30) {
        sql.push_str(d.pick(GAPS));
        sql.push_str(d.pick(COMMENTS));
    }
    sql
}

#[test]
#[ignore = "needs a live PostgreSQL: set FRESHET_PG_URL"]
fn normalizing_never_changes_what_postgres_reads() {
    let url = std::env::var("FRESHET_PG_URL").expect("FRESHET_PG_URL is set");
    let cases: usize = std::env::var("FRESHET_TEXT_ORACLE_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(500);
    let mut d = Draw(0x9e37_79b9_7f4a_7c15);
    let (mut normalized, mut errors, mut old_moved) = (0, 0, None);
    for _ in 0..cases {
        let sql = query(&mut d);
        let now = normalize_sql(&sql);
        let old = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        if now == sql && old_moved.is_some() {
            continue;
        }
        let written = run(&url, &sql);
        if now != sql {
            normalized += 1;
            errors += usize::from(written.is_none());
            assert_eq!(
                run(&url, &now),
                written,
                "normalizing changed what PostgreSQL reads:\n{sql:?}\n{now:?}"
            );
        }
        if old_moved.is_none() && run(&url, &old) != written {
            old_moved = Some(sql);
        }
    }
    println!(
        "{cases} queries, {normalized} changed by normalizing ({errors} errors as written), none read differently"
    );
    assert!(
        normalized * 2 > cases,
        "most queries have whitespace to collapse"
    );
    assert!(
        old_moved.is_some(),
        "the old normalization changed no query's meaning: these queries prove nothing"
    );
}
