use super::*;
use freshet_core::plan_backfill;

fn cat(entries: &[(&str, &[&str])]) -> Catalog {
    entries
        .iter()
        .map(|(t, cols)| (t.to_string(), cols.iter().map(|c| c.to_string()).collect()))
        .collect()
}

fn known(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn refs(c: &Column) -> Vec<(String, String)> {
    c.upstream
        .iter()
        .map(|r| (r.model.clone(), r.column.clone()))
        .collect()
}

fn col<'a>(cols: &'a [Column], name: &str) -> &'a Column {
    cols.iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

#[test]
fn qualified_refs_resolve_to_exact_columns() {
    let catalog = cat(&[("raw", &["a", "b"])]);
    let l = analyze(
        "select raw.a as x, raw.b as y from raw",
        &known(&["raw"]),
        &catalog,
    )
    .unwrap();
    assert_eq!(l.depends_on, vec!["raw".to_string()]);
    assert_eq!(refs(col(&l.columns, "x")), vec![("raw".into(), "a".into())]);
    assert_eq!(refs(col(&l.columns, "y")), vec![("raw".into(), "b".into())]);
}

#[test]
fn expression_over_two_columns_lists_both() {
    let catalog = cat(&[("raw", &["a", "b"])]);
    let l = analyze("select a + b as total from raw", &known(&["raw"]), &catalog).unwrap();
    assert_eq!(
        refs(col(&l.columns, "total")),
        vec![("raw".into(), "a".into()), ("raw".into(), "b".into())]
    );
}

#[test]
fn join_uses_alias_to_disambiguate() {
    let catalog = cat(&[("orders", &["id", "amount"]), ("users", &["id", "name"])]);
    let sql = "select o.amount as amt, u.name as nm from orders o join users u on o.id = u.id";
    let l = analyze(sql, &known(&["orders", "users"]), &catalog).unwrap();
    assert_eq!(
        l.depends_on,
        vec!["orders".to_string(), "users".to_string()]
    );
    // Each column is its own value plus the join keys: which rows exist is decided
    // by `o.id = u.id`, so a change to either key reaches both columns.
    assert_eq!(
        refs(col(&l.columns, "amt")),
        vec![
            ("orders".into(), "amount".into()),
            ("orders".into(), "id".into()),
            ("users".into(), "id".into())
        ]
    );
    assert_eq!(
        refs(col(&l.columns, "nm")),
        vec![
            ("orders".into(), "id".into()),
            ("users".into(), "id".into()),
            ("users".into(), "name".into())
        ]
    );
}

#[test]
fn wildcard_expands_against_catalog() {
    let catalog = cat(&[("raw", &["a", "b"])]);
    let l = analyze("select * from raw", &known(&["raw"]), &catalog).unwrap();
    assert_eq!(
        l.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(refs(col(&l.columns, "a")), vec![("raw".into(), "a".into())]);
}

#[test]
fn wildcard_over_unknown_schema_errors() {
    // raw not in catalog → cannot enumerate its columns.
    let err = analyze("select * from raw", &known(&["raw"]), &Catalog::new()).unwrap_err();
    assert!(err.to_string().contains("schema is unknown"), "got: {err}");
}

#[test]
fn cte_flattens_to_real_upstreams() {
    let catalog = cat(&[("raw", &["a", "b"])]);
    let sql = "with s as (select a as aa from raw) select aa as final from s";
    let l = analyze(sql, &known(&["raw"]), &catalog).unwrap();
    // depends_on excludes the CTE name `s`; only the real model `raw`.
    assert_eq!(l.depends_on, vec!["raw".to_string()]);
    // `final` traces through the CTE back to raw.a.
    assert_eq!(
        refs(col(&l.columns, "final")),
        vec![("raw".into(), "a".into())]
    );
}

#[test]
fn a_scalar_subquery_reads_what_it_returns() {
    let catalog = cat(&[("raw", &["a"]), ("other", &["k", "j"])]);
    let sql = "select a, (select max(k) from other) as m from raw";
    let l = analyze(sql, &known(&["raw", "other"]), &catalog).unwrap();
    assert_eq!(refs(col(&l.columns, "a")), vec![("raw".into(), "a".into())]);
    // `m` is `other.k`'s maximum, once per row of `raw`: `raw.a` carries those rows.
    // `other.j` decides nothing.
    assert_eq!(
        refs(col(&l.columns, "m")),
        vec![("other".into(), "k".into()), ("raw".into(), "a".into())]
    );
}

#[test]
fn a_correlated_subquery_reads_the_columns_it_correlates_on() {
    let catalog = cat(&[
        ("customers", &["id", "name"]),
        ("orders", &["id", "customer_id", "amount", "note"]),
    ]);
    let sql = "select c.name, (select sum(o.amount) from orders o where o.customer_id = c.id) \
               as total from customers c";
    let l = analyze(sql, &known(&["customers", "orders"]), &catalog).unwrap();
    assert_eq!(
        refs(col(&l.columns, "total")),
        vec![
            ("customers".into(), "id".into()),
            ("orders".into(), "amount".into()),
            ("orders".into(), "customer_id".into()),
        ]
    );
    assert_eq!(
        refs(col(&l.columns, "name")),
        vec![("customers".into(), "name".into())]
    );
}

#[test]
fn in_and_exists_decide_rows_by_what_they_read() {
    let catalog = cat(&[("a", &["id", "x"]), ("b", &["id", "flag", "other"])]);
    let models = known(&["a", "b"]);
    let semi = analyze(
        "select a.x from a where a.id in (select id from b where b.flag)",
        &models,
        &catalog,
    )
    .unwrap();
    assert_eq!(
        refs(col(&semi.columns, "x")),
        vec![
            ("a".into(), "id".into()),
            ("a".into(), "x".into()),
            ("b".into(), "flag".into()),
            ("b".into(), "id".into()),
        ]
    );
    // `exists` asks only whether rows come back: the select list reads nothing.
    let exists = analyze(
        "select a.x from a where exists (select b.other from b where b.id = a.id)",
        &models,
        &catalog,
    )
    .unwrap();
    assert_eq!(
        refs(col(&exists.columns, "x")),
        vec![
            ("a".into(), "id".into()),
            ("a".into(), "x".into()),
            ("b".into(), "id".into()),
        ]
    );
    // A function in the select list may be set-returning — one this analysis does
    // not know by name makes zero or more rows from what it reads — so `exists`
    // reads that too, with or without a FROM.
    for sql in [
        "select a.x from a where exists (select my_srf(b.other) from b where b.id = a.id)",
        "select a.x from a where exists (select my_srf((select max(other) from b)))",
    ] {
        let l = analyze(sql, &models, &catalog).unwrap();
        let got = refs(col(&l.columns, "x"));
        assert!(
            got.contains(&("b".into(), "other".into())),
            "`{sql}` must read b.other, got {got:?}"
        );
    }
    // With nothing filtering it, `exists` still reads which rows `b` has.
    let any = analyze(
        "select a.x from a where not exists (select 1 from b)",
        &models,
        &catalog,
    )
    .unwrap();
    assert_eq!(
        refs(col(&any.columns, "x")),
        vec![("a".into(), "x".into()), ("b".into(), "id".into())]
    );
}

#[test]
fn a_name_resolves_in_the_nearest_scope_that_has_it() {
    let catalog = cat(&[("a", &["k", "v"]), ("b", &["k", "v"]), ("c", &["kk"])]);
    let models = known(&["a", "b", "c"]);
    // The subquery's own `a` is `b`: the outer `a` is hidden.
    let shadowed = analyze(
        "select (select max(a.v) from b a) as m from a",
        &models,
        &catalog,
    )
    .unwrap();
    assert_eq!(
        refs(col(&shadowed.columns, "m")),
        vec![("a".into(), "k".into()), ("b".into(), "v".into())]
    );
    // Unqualified: `kk` is not `b`'s, so it is the enclosing SELECT's.
    let unqualified = analyze(
        "select (select max(v) from b where k = kk) as m from c",
        &models,
        &catalog,
    )
    .unwrap();
    assert_eq!(
        refs(col(&unqualified.columns, "m")),
        vec![
            ("b".into(), "k".into()),
            ("b".into(), "v".into()),
            ("c".into(), "kk".into()),
        ]
    );
    // Two levels down, a name still reaches the outermost SELECT.
    let nested = analyze(
        "select (select max(b.v) from b where exists (select 1 from c where c.kk = a.k)) as m \
         from a",
        &models,
        &catalog,
    )
    .unwrap();
    assert_eq!(
        refs(col(&nested.columns, "m")),
        vec![
            ("a".into(), "k".into()),
            ("b".into(), "v".into()),
            ("c".into(), "kk".into()),
        ]
    );
}

#[test]
fn a_subquery_that_cannot_be_proven_stays_conservative() {
    let catalog = cat(&[("a", &["k", "v"]), ("b", &["k", "v"]), ("opaque_src", &[])]);
    let models = known(&["a", "b"]);
    for sql in [
        // A name neither the subquery nor the SELECT around it has.
        "select (select max(v) from b where k = nowhere) as m from a",
        // An unqualified name, while a source of unknown columns could hold it.
        "select (select max(v) from opaque_src where k = 1) as m from a",
        // `*` over a source of unknown columns.
        "select (select count(*) from (select * from opaque_src) s) as m from a",
        // `s.k`: no source is `s`, and `b` has a column `s` it could be a field of.
        "select (select max(s.k) from (select k as s, v from b) t) as m from a",
        // A LATERAL subquery resolves only against its own FROM.
        "select (select max(l.w) from b, lateral (select a.v as w) l) as m from a",
        // A function's subquery argument is not analyzed.
        "select (select max(v) from b) + array_length(array(select k from b), 1) as m from a",
        // `public.a.v` names the table `a`, which an alias hides: it is the outer
        // `a`, not the inner `b` called `a`. A name of three parts proves nothing.
        "select (select public.a.v from b a limit 1) as m from public.a",
    ] {
        let l = analyze(sql, &models, &catalog).unwrap();
        assert!(
            col(&l.columns, "m").upstream.is_empty(),
            "`{sql}` must be conservative, got {:?}",
            refs(col(&l.columns, "m"))
        );
    }
}

#[test]
fn a_change_a_subquery_does_not_read_rebuilds_nothing_through_it() {
    let p = project(
        &[("src_a", &["id", "x"]), ("src_b", &["id", "flag", "note"])],
        &[
            ("a", "select id, x from src_a"),
            ("b", "select id, flag, note from src_b"),
            (
                "semi",
                "select a.x from a where a.id in (select id from b where flag)",
            ),
            (
                "scalar",
                "select a.id, (select count(*) from b where b.id = a.id) as n from a",
            ),
            (
                "exists",
                "select a.x from a where exists (select 1 from b where b.id = a.id)",
            ),
        ],
    );
    let changed = |cols: &[&str]| {
        plan_backfill(
            &p,
            &BTreeMap::from([(
                "b".to_string(),
                cols.iter().map(|c| c.to_string()).collect(),
            )]),
        )
        .models
    };
    // `note` reaches none of them.
    assert_eq!(changed(&["note"]), vec!["b".to_string()]);
    // `id` reaches all three; `flag` only the one that filters on it.
    for reader in ["semi", "scalar", "exists"] {
        assert!(changed(&["id"]).contains(&reader.to_string()), "{reader}");
    }
    assert!(changed(&["flag"]).contains(&"semi".to_string()));
    assert!(!changed(&["flag"]).contains(&"scalar".to_string()));
    assert!(!changed(&["flag"]).contains(&"exists".to_string()));
}

#[test]
fn derived_table_in_from() {
    let catalog = cat(&[("raw", &["a", "b"])]);
    let sql = "select t.a as x from (select a, b from raw) t";
    let l = analyze(sql, &known(&["raw"]), &catalog).unwrap();
    assert_eq!(refs(col(&l.columns, "x")), vec![("raw".into(), "a".into())]);
}

#[test]
fn union_merges_branch_lineage() {
    let catalog = cat(&[("a", &["x"]), ("b", &["x"])]);
    let sql = "select x from a union all select x from b";
    let l = analyze(sql, &known(&["a", "b"]), &catalog).unwrap();
    assert_eq!(
        refs(col(&l.columns, "x")),
        vec![("a".into(), "x".into()), ("b".into(), "x".into())]
    );
}

#[test]
fn build_project_links_and_prunes_end_to_end() {
    // raw(a,b) -> stg(a,b) -> mart_a(reads stg.a), mart_b(reads stg.b)
    let sources = cat(&[("raw", &["a", "b"])]);
    let models = vec![
        ("stg".to_string(), "select a, b from raw".to_string()),
        ("mart_a".to_string(), "select a as x from stg".to_string()),
        ("mart_b".to_string(), "select b as y from stg".to_string()),
    ];
    let project = build_project(&models, &sources).unwrap();

    // The derived column lineage feeds freshet-core's pruning directly.
    let only_a = BTreeMap::from([("stg".to_string(), BTreeSet::from(["a".to_string()]))]);
    let plan = plan_backfill(&project, &only_a);
    assert!(plan.models.contains(&"mart_a".to_string()));
    assert!(
        !plan.models.contains(&"mart_b".to_string()),
        "mart_b reads stg.b, not stg.a"
    );
}

#[test]
fn duplicate_model_names_error() {
    let sources = cat(&[("raw", &["a"])]);
    let models = vec![
        ("m".to_string(), "select a from raw".to_string()),
        ("m".to_string(), "select a from raw".to_string()),
    ];
    let err = build_project(&models, &sources).unwrap_err();
    assert!(
        err.to_string().contains("duplicate model name"),
        "got: {err}"
    );
}

#[test]
fn top_level_cte_is_not_a_model_dep() {
    // A top-level CTE shadows the same-named model for the whole query.
    let q = parse_single_query("with stg as (select 1 x) select x from stg").unwrap();
    assert!(referenced_models(&q, &known(&["stg"])).is_empty());
}

#[test]
fn nested_cte_does_not_hide_outer_model_dep() {
    // Outer query truly depends on model `foo`; a *nested* CTE also named `foo`
    // must not suppress that outer dependency (the dangerous under-attribution).
    let sql = "select foo.a from foo, (with foo as (select 1 b) select b from foo) t";
    let q = parse_single_query(sql).unwrap();
    assert!(
        referenced_models(&q, &known(&["foo"])).contains(&"foo".to_string()),
        "outer model dep must survive a nested CTE of the same name"
    );
}

// ---- soundness: every way a model can read an upstream reaches its lineage ----

fn project(sources: &[(&str, &[&str])], models: &[(&str, &str)]) -> Project {
    let models: Vec<(String, String)> = models
        .iter()
        .map(|(n, sql)| (n.to_string(), sql.to_string()))
        .collect();
    build_project(&models, &cat(sources)).unwrap()
}

/// Every model a direct change to `model` must rebuild.
fn rebuilt_by(p: &Project, model: &str) -> Vec<String> {
    let cols = p.get(model).unwrap().output_columns();
    plan_backfill(p, &BTreeMap::from([(model.to_string(), cols)])).models
}

#[test]
fn an_import_cte_reads_the_model_it_shadows() {
    // The dbt import-CTE idiom: inside its own body the name is the real model.
    let sql = "with orders as (select id, amount from orders) select amount from orders";
    let q = parse_single_query(sql).unwrap();
    assert_eq!(
        referenced_models(&q, &known(&["orders"])),
        vec!["orders".to_string()]
    );

    let l = analyze(
        sql,
        &known(&["orders"]),
        &cat(&[("orders", &["id", "amount"])]),
    )
    .unwrap();
    assert_eq!(l.depends_on, vec!["orders".to_string()]);
    assert_eq!(
        refs(col(&l.columns, "amount")),
        vec![("orders".into(), "amount".into())]
    );
}

#[test]
fn a_later_cte_hides_nothing_from_an_earlier_one() {
    // `b` is a CTE only from the second CTE on: the first reads the real model `b`.
    let sql = "with a as (select x from b), b as (select x from a) select x from b";
    let q = parse_single_query(sql).unwrap();
    assert_eq!(referenced_models(&q, &known(&["b"])), vec!["b".to_string()]);
}

#[test]
fn a_qualified_name_is_never_a_cte() {
    let sql = "with orders as (select 1 as x) select o.amount from analytics.orders o";
    let q = parse_single_query(sql).unwrap();
    assert_eq!(
        referenced_models(&q, &known(&["orders"])),
        vec!["orders".to_string()]
    );
}

#[test]
fn a_recursive_cte_reading_itself_is_not_a_model_dep_and_proves_nothing() {
    let sql = "with recursive t (n) as (select 1 union all select n + 1 from t where n < 5) \
               select n from t";
    let q = parse_single_query(sql).unwrap();
    assert!(referenced_models(&q, &known(&["t"])).is_empty());
    let l = analyze(sql, &known(&["t"]), &Catalog::new()).unwrap();
    assert!(col(&l.columns, "n").upstream.is_empty());
}

#[test]
fn an_unquoted_name_reads_the_model_whatever_its_case() {
    let q = parse_single_query("select x from Orders").unwrap();
    assert_eq!(
        referenced_models(&q, &known(&["orders"])),
        vec!["orders".to_string()]
    );
    let q = parse_single_query(r#"select x from "Orders""#).unwrap();
    assert!(
        referenced_models(&q, &known(&["orders"])).is_empty(),
        "a quoted name is exact"
    );
}

#[test]
fn import_cte_lineage_does_not_depend_on_model_names() {
    // The reader sorts before `orders` and uses `*`: it must still be analyzed after
    // `orders` (its edge is real), so the build neither fails nor loses lineage.
    let p = project(
        &[("raw", &["id", "amount"])],
        &[
            ("orders", "select id, amount from raw"),
            (
                "a_reader",
                "with orders as (select * from orders) select amount from orders",
            ),
        ],
    );
    let reader = p.get("a_reader").unwrap();
    assert_eq!(reader.depends_on, vec!["orders".to_string()]);
    assert_eq!(
        refs(col(&reader.columns, "amount")),
        vec![("orders".into(), "amount".into())]
    );
    assert_eq!(
        rebuilt_by(&p, "orders"),
        vec!["orders".to_string(), "a_reader".to_string()]
    );
}

#[test]
fn every_way_of_reading_a_changed_model_rebuilds_the_reader() {
    // Each reader's rows or values depend on `b`, and none of them lists a column
    // of `b` in its projection the old way: a filter, a join key, an import CTE, an
    // uncertain CTE column next to a certain one, an uncertain UNION branch.
    let p = project(
        &[("src_a", &["id", "x"]), ("src_b", &["id", "flag"])],
        &[
            ("a", "select id, x from src_a"),
            ("b", "select id, flag from src_b"),
            (
                "filtered",
                "select a.x from a join b on a.id = b.id where b.flag",
            ),
            (
                "import_cte",
                "with b as (select id, flag from b) select b.flag from b",
            ),
            (
                "mixed_cte",
                "with t as (select (select max(flag) from b) as m, a.x from a) \
                 select t.m + t.x as z from t",
            ),
            (
                "mixed_union",
                "select a.x from a union all select (select max(flag) from b) as x from a",
            ),
            ("crossed", "select a.x from a cross join b"),
            ("semi", "select a.x from a where a.id in (select id from b)"),
        ],
    );
    let rebuilt = rebuilt_by(&p, "b");
    for reader in [
        "filtered",
        "import_cte",
        "mixed_cte",
        "mixed_union",
        "crossed",
        "semi",
    ] {
        assert!(
            rebuilt.contains(&reader.to_string()),
            "{reader} reads b but was skipped: {rebuilt:?}"
        );
    }
    assert!(!rebuilt.contains(&"a".to_string()));
}

#[test]
fn a_row_count_computed_from_another_model_decides_the_rows() {
    // `cfg` reaches these readers only through how many rows they keep, or where
    // they start: no column of theirs names it. Whatever spelling the count takes,
    // a change to `cfg` changes their rows, and everything downstream of them.
    let p = project(
        &[("src_a", &["id", "x"]), ("src_cfg", &["n"])],
        &[
            ("a", "select id, x from src_a"),
            ("cfg", "select n from src_cfg"),
            (
                "limited",
                "select a.x from a order by a.x limit (select n from cfg)",
            ),
            (
                "topped",
                "select top ((select n from cfg)) a.x from a order by a.x",
            ),
            (
                "offset",
                "select a.x from a order by a.x offset (select n from cfg) rows",
            ),
            ("after_topped", "select x from topped"),
        ],
    );
    let rebuilt = rebuilt_by(&p, "cfg");
    for reader in ["limited", "topped", "offset", "after_topped"] {
        assert!(
            rebuilt.contains(&reader.to_string()),
            "{reader}'s rows depend on cfg but it was skipped: {rebuilt:?}"
        );
    }
    // A constant count decides nothing about `cfg`.
    let p = project(
        &[("src_a", &["id", "x"]), ("src_cfg", &["n"])],
        &[
            ("a", "select id, x from src_a"),
            ("cfg", "select n from src_cfg"),
            ("top_const", "select top 5 a.x from a order by a.x"),
            (
                "fetch_const",
                "select a.x from a order by a.x fetch first 5 rows only",
            ),
        ],
    );
    assert_eq!(rebuilt_by(&p, "cfg"), vec!["cfg".to_string()]);
    // sqlparser 0.52 takes only a literal FETCH count, so a computed one is refused
    // outright — never analyzed as if it decided nothing. (The analyzer checks the
    // FETCH quantity too, for the day the parser accepts an expression there.)
    let models = [
        ("cfg".to_string(), "select 1 as n".to_string()),
        (
            "fetched".to_string(),
            "select n from cfg order by n fetch first (select n from cfg) rows only".to_string(),
        ),
    ];
    assert!(build_project(&models, &Catalog::new()).is_err());
}

#[test]
fn a_changed_row_set_reaches_columns_that_never_name_the_model() {
    // `orders_enriched` joins users; `revenue` reads only its `amount`. When users'
    // rows change, the join drops orders — so revenue changes although it never
    // names a users column. Before: amount carried only orders.amount, and revenue
    // was skipped.
    let p = project(
        &[
            ("raw_orders", &["id", "uid", "amount"]),
            ("raw_users", &["id", "name"]),
        ],
        &[
            ("orders", "select id, uid, amount from raw_orders"),
            ("users", "select id, name from raw_users"),
            (
                "orders_enriched",
                "select o.id, o.amount, u.name from orders o join users u on o.uid = u.id",
            ),
            (
                "revenue",
                "select sum(amount) as total from orders_enriched",
            ),
        ],
    );
    let rebuilt = rebuilt_by(&p, "users");
    assert!(rebuilt.contains(&"revenue".to_string()), "{rebuilt:?}");
}

#[test]
fn column_pruning_still_holds_where_rows_cannot_change() {
    // A value-only change to one column of `stg` (its rows are untouched) still
    // skips the mart that reads only the other column — the precision is kept
    // exactly where it is sound.
    let p = project(
        &[("raw", &["id", "a", "b"])],
        &[
            ("stg", "select id, a, b from raw"),
            ("mart_a", "select id, a from stg"),
            ("mart_b", "select id, b from stg"),
        ],
    );
    let only_b = BTreeMap::from([("stg".to_string(), BTreeSet::from(["b".to_string()]))]);
    let plan = plan_backfill(&p, &only_b);
    assert!(plan.models.contains(&"mart_b".to_string()));
    assert!(
        !plan.models.contains(&"mart_a".to_string()),
        "{:?}",
        plan.models
    );
}

#[test]
fn row_deciding_clauses_reach_every_column() {
    let catalog = cat(&[("t", &["k", "v", "w", "ts"])]);
    let models = known(&["t"]);
    let lin = |sql: &str| analyze(sql, &models, &catalog).unwrap();
    let has = |l: &ModelLineage, c: &str, r: &str| {
        refs(col(&l.columns, c)).contains(&("t".to_string(), r.to_string()))
    };

    let l = lin("select k, sum(v) as s from t group by k");
    assert!(
        has(&l, "s", "k"),
        "grouping keys decide each aggregate's rows"
    );

    let l = lin("select k, sum(v) as s from t group by 1");
    assert!(has(&l, "s", "k"), "positional GROUP BY");

    let l = lin("select k, sum(v) as s from t group by k having sum(w) > 0");
    assert!(has(&l, "k", "w"), "HAVING decides which groups exist");

    let l = lin("select distinct k, v from t");
    assert!(
        has(&l, "k", "v") && has(&l, "v", "k"),
        "DISTINCT compares every output"
    );

    let l = lin("select k from t order by ts desc limit 10");
    assert!(
        has(&l, "k", "ts"),
        "the ORDER BY of a LIMIT decides the rows"
    );

    let l = lin("select k from t order by ts desc");
    assert!(
        !has(&l, "k", "ts"),
        "an ORDER BY alone decides nothing a table keeps"
    );

    let l = lin("select count(*) as n from t");
    assert!(
        !col(&l.columns, "n").upstream.is_empty(),
        "count(*) is the row set, which is proven"
    );
    assert!(
        has(&l, "n", "k"),
        "the row set is carried by one of t's columns"
    );

    let l = lin("select row_number() over w as rn from t window w as (partition by k order by ts)");
    assert!(
        has(&l, "rn", "k") && has(&l, "rn", "ts"),
        "a named window's terms"
    );
}

#[test]
fn a_union_that_deduplicates_compares_every_column() {
    let catalog = cat(&[("a", &["x", "y"]), ("b", &["x", "y"])]);
    let l = analyze(
        "select x, y from a union select x, y from b",
        &known(&["a", "b"]),
        &catalog,
    )
    .unwrap();
    let x = refs(col(&l.columns, "x"));
    assert!(x.contains(&("a".into(), "y".into())) && x.contains(&("b".into(), "y".into())));
}

#[test]
fn wildcard_options_rename_replace_and_drop_columns() {
    let catalog = cat(&[("t", &["k", "v", "w"])]);
    let l = analyze(
        "select * exclude (w) rename (k as key) from t",
        &known(&["t"]),
        &catalog,
    )
    .unwrap();
    assert_eq!(
        l.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["key", "v"]
    );
    let l = analyze("select * replace (w as v) from t", &known(&["t"]), &catalog).unwrap();
    assert_eq!(refs(col(&l.columns, "v")), vec![("t".into(), "w".into())]);
}

#[test]
fn cte_column_aliases_name_the_outputs() {
    let catalog = cat(&[("t", &["k", "v"])]);
    let l = analyze(
        "with c (key, val) as (select k, v from t) select key, val from c",
        &known(&["t"]),
        &catalog,
    )
    .unwrap();
    assert_eq!(refs(col(&l.columns, "val")), vec![("t".into(), "v".into())]);
}

#[test]
fn a_table_function_source_proves_nothing_and_refuses_star() {
    let catalog = cat(&[("t", &["k", "arr"])]);
    let l = analyze(
        "select t.k, u.v from t cross join unnest(t.arr) as u (v)",
        &known(&["t"]),
        &catalog,
    )
    .unwrap();
    assert!(
        col(&l.columns, "k").upstream.is_empty(),
        "UNNEST multiplies t's rows"
    );
    let err = analyze(
        "select * from t cross join unnest(t.arr) as u (v)",
        &known(&["t"]),
        &catalog,
    )
    .unwrap_err();
    assert!(err.to_string().contains("cannot be derived"), "{err}");
}

#[test]
fn a_quoted_cte_name_hides_only_its_exact_spelling() {
    // `orders` folds to lowercase; the CTE is the case-sensitive "Orders". The query
    // reads the real model, in lineage as in `depends_on`.
    let sql = r#"with "Orders" as (select 1 as x) select amount from orders"#;
    let l = analyze(sql, &known(&["orders"]), &cat(&[("orders", &["amount"])])).unwrap();
    assert_eq!(l.depends_on, vec!["orders".to_string()]);
    assert_eq!(
        refs(col(&l.columns, "amount")),
        vec![("orders".into(), "amount".into())]
    );
}

#[test]
fn a_set_returning_function_in_the_projection_decides_the_rows() {
    // `u` has abs(v) % 3 + 1 rows per row of `a`: its row count moves with a.v even
    // when a.v changes value only. `d` reads only u.k — its rows are u's rows.
    let p = project(
        &[("src", &["k", "v"])],
        &[
            ("a", "select k, v from src"),
            (
                "u",
                "select k, v, generate_series(1, abs(v) % 3 + 1) as w from a",
            ),
            ("d", "select k from u"),
        ],
    );
    let only_v = BTreeMap::from([("a".to_string(), BTreeSet::from(["v".to_string()]))]);
    let plan = plan_backfill(&p, &only_v);
    assert!(plan.models.contains(&"d".to_string()), "{:?}", plan.models);

    // Databricks spells it explode(); Postgres and DuckDB unnest().
    for srf in ["explode(tags)", "unnest(tags)", "posexplode(tags)"] {
        let l = analyze(
            &format!("select id, {srf} as tag from t"),
            &known(&["t"]),
            &cat(&[("t", &["id", "tags"])]),
        )
        .unwrap();
        assert!(
            refs(col(&l.columns, "id")).contains(&("t".into(), "tags".into())),
            "{srf}: `id` repeats once per element of `tags`"
        );
    }
}

#[test]
fn a_declared_set_returning_function_in_the_projection_decides_the_rows() {
    let catalog = cat(&[("up", &["x", "y"])]);
    let lineage = |sql: &str, reading: Reading| {
        analyze_with(sql, &known(&["up"]), &catalog, reading).unwrap()
    };
    let sql = "select x, analytics.draw_rows(y) as d from up";
    // Undeclared, a function of the project's own reads as one of one value: `x`
    // reads `x` alone.
    let undeclared = lineage(sql, Reading::new(Folding::AsWritten));
    assert_eq!(
        refs(col(&undeclared.columns, "x")),
        [("up".into(), "x".into())]
    );
    // Declared, `x` repeats once per row it returns for `y`.
    let reading =
        || Reading::new(Folding::AsWritten).with_set_returning_functions(["ANALYTICS.Draw_Rows"]);
    let declared = lineage(sql, reading());
    assert_eq!(
        refs(col(&declared.columns, "x")),
        [("up".into(), "x".into()), ("up".into(), "y".into())]
    );
    // Inside another call too, and in a CTE whose reader keeps only `x`.
    let nested = "with s as (select x, coalesce(draw_rows(y), 0) as d from up) select x from s";
    assert_eq!(
        refs(col(&lineage(nested, reading()).columns, "x")),
        [("up".into(), "x".into()), ("up".into(), "y".into())]
    );
    // A function of another name stays one of one value.
    let other = lineage("select x, draw_row(y) as d from up", reading());
    assert_eq!(refs(col(&other.columns, "x")), [("up".into(), "x".into())]);
    // Declared volatile too, it draws other rows on every rebuild: every column.
    let both = reading().with_volatile_functions(["draw_rows"]);
    let volatile: Vec<String> = lineage(sql, both)
        .columns
        .iter()
        .filter(|c| c.volatile)
        .map(|c| c.name.clone())
        .collect();
    assert_eq!(volatile, ["x", "d"]);
}

#[test]
fn a_build_declaring_a_set_returning_function_rebuilds_its_siblings_readers() {
    let models = pairs(&[
        ("a", "select x, y from up"),
        ("stg", "select x, draw_rows(y) as d from a"),
        ("reads_x", "select x from stg"),
    ]);
    let sources = cat(&[("up", &["x", "y"])]);
    let build = |reading: Reading| {
        build_project_taking(&models, &sources, None, reading, |_, _| {})
            .unwrap()
            .project
    };
    // `a.y` changes: how many rows `stg` has for each `x` may too.
    let changed = BTreeMap::from([("a".to_string(), BTreeSet::from(["y".to_string()]))]);
    let undeclared = build(Reading::new(Folding::AsWritten));
    assert_eq!(plan_backfill(&undeclared, &changed).models, ["a", "stg"]);
    let declared = build(Reading::new(Folding::Lower).with_set_returning_functions(["draw_rows"]));
    assert_eq!(
        plan_backfill(&declared, &changed).models,
        ["a", "stg", "reads_x"]
    );
}

// ---- functions Freshet does not know: named, never refused ------------------

fn unknown(models: &[(&str, &str)], reading: Reading) -> Vec<(String, String)> {
    let sources = cat(&[("up", &["x", "y"])]);
    build_project_taking(
        &pairs(models),
        &sources,
        Some(Undeclared::Refuse),
        reading,
        |_, _| {},
    )
    .unwrap()
    .unknown_functions
    .into_iter()
    .map(|u| (u.model, u.function))
    .collect()
}

#[test]
fn a_call_to_a_function_freshet_does_not_know_in_a_select_list_is_named() {
    let models = [
        // Built in, in any case, a warehouse's own, SQL's syntax: known.
        (
            "known",
            "select upper(x), COALESCE(y, 0), iff(x > 0, 1, 0), safe_divide(x, y), \
                   current_date, unnest(array[x]), sum(x) over (), pg_catalog.lower(x) from up",
        ),
        // The project's own, qualified or not, nested in another call, twice: named
        // once each, as written, in the order first called.
        (
            "calls",
            "select analytics.draw_rows(y) as d, upper(score(x)), score(y) from up",
        ),
        // Not in a select list: a filter, a join, a grouping key.
        (
            "filters",
            "select x from up where score(x) > 0 group by bucket(y), x",
        ),
        // In a CTE's list, a derived table's and a scalar subquery's: each a select
        // list of its own.
        (
            "nested",
            "with s as (select x, tag(x) as t from up) \
                    select (select label(y) from up limit 1) as l, t \
                    from (select x, t from s) as d",
        ),
        // An aggregate's or a window's call, or one inside its arguments, returns no
        // rows: not named.
        (
            "aggregates",
            "select x, my_agg(y) over (partition by x), sum(score(y)), \
                        my_count(distinct y), my_pct(0.5) within group (order by y) \
                        from up group by x",
        ),
    ];
    assert_eq!(
        unknown(&models, Reading::new(Folding::AsWritten)),
        [
            ("calls".into(), "analytics.draw_rows".into()),
            ("calls".into(), "score".into()),
            ("nested".into(), "tag".into()),
            ("nested".into(), "label".into()),
        ]
    );
}

#[test]
fn a_declared_function_is_known_and_a_volatile_one_is_not() {
    let models = [(
        "m",
        "select draw_rows(y), score(x), shuffle_bucket(x) from up",
    )];
    let reading = || {
        Reading::new(Folding::Lower)
            .with_set_returning_functions(["analytics.draw_rows"])
            .with_scalar_functions(["\"SCORE\""])
            .with_volatile_functions(["shuffle_bucket"])
    };
    // Declared set-returning or scalar, by its last name in any case: known. Declared
    // volatile says nothing of its rows.
    assert_eq!(
        unknown(&models, reading()),
        [("m".into(), "shuffle_bucket".into())]
    );
    // Folded as the build folds: Snowflake's upper case names the call as it reads.
    assert_eq!(
        unknown(&models, Reading::new(Folding::Upper)),
        [
            ("m".into(), "DRAW_ROWS".into()),
            ("m".into(), "SCORE".into()),
            ("m".into(), "SHUFFLE_BUCKET".into()),
        ]
    );
}

#[test]
fn unknown_functions_are_reported_only_when_the_build_checks_and_never_refused() {
    let models = pairs(&[("m", "select score(x) from up")]);
    let sources = cat(&[("up", &["x"])]);
    let unchecked =
        build_project_taking(&models, &sources, None, Folding::AsWritten, |_, _| {}).unwrap();
    assert!(unchecked.unknown_functions.is_empty());
    // Refusing undeclared tables refuses no function.
    let refusing = build_project_with(&models, &sources, Undeclared::Refuse).unwrap();
    assert_eq!(refusing.unknown_functions.len(), 1);
    assert_eq!(
        refusing.unknown_functions[0].to_string(),
        "model `m` calls `score` in a select list, a function Freshet does not know, \
         and reads it as returning one value"
    );
}

#[test]
fn unknown_functions_in_answers_as_the_build_does_for_each_model() {
    let models = [
        ("a", "select score(x) as s from up"),
        ("b", "select tag(s), upper(s) from a"),
    ];
    let reading = Reading::new(Folding::Lower).with_scalar_functions(["tag"]);
    let built = unknown(&models, reading.clone());
    let checked: Vec<(&str, &str)> = models.to_vec();
    let alone: Vec<(String, String)> = unknown_functions_in(&checked, &reading)
        .unwrap()
        .into_iter()
        .map(|u| (u.model, u.function))
        .collect();
    assert_eq!(alone, built);
    assert_eq!(alone, [("a".to_string(), "score".to_string())]);
    assert!(unknown_functions_in(&[("bad", "select from")], &reading).is_err());
}

#[test]
fn the_builtin_lists_read_case_blind_and_hold_each_warehouse() {
    for name in [
        "upper",
        "UPPER",
        "coalesce",
        "array_cat",
        "date_trunc",
        "row_number",
        "iff",
        "div0",
        "safe_divide",
        "farm_fingerprint",
        "named_struct",
        "get_json_object",
        "getdate",
        "nvl",
        "listagg",
        "st_distance",
        "levenshtein",
        "explode",
        "random",
        "unix_timestamp",
        "sysdate",
        "jsonb_path_query_tz",
    ] {
        assert!(is_builtin_function(name), "{name} is built in");
    }
    for name in ["score", "draw_rows", "", "upper_case", "#"] {
        assert!(!is_builtin_function(name), "{name} is not built in");
    }
    assert!(is_set_returning_function("jsonb_path_query_tz"));
    assert!(is_set_returning_function("pg_ls_dir"));
}

#[test]
fn a_declared_warehouse_has_only_its_own_builtins() {
    use Warehouse::*;
    // Each warehouse's own list, SQL's syntax, and the shared set-returning, aggregate
    // and volatile lists; Redshift has PostgreSQL's too, PostgreSQL its extensions'.
    let has = [
        (
            Postgres,
            &[
                "upper",
                "COALESCE",
                "st_distance",
                "levenshtein",
                "generate_series",
                "listagg",
                "random",
            ][..],
        ),
        (
            Redshift,
            &[
                "getdate",
                "upper",
                "jsonb_path_query_tz",
                "explode",
                "st_distance",
            ],
        ),
        (Snowflake, &["iff", "div0", "split", "complete"]),
        (
            BigQuery,
            &["safe_divide", "farm_fingerprint", "split", "st_distance"],
        ),
        (
            Databricks,
            &["named_struct", "get_json_object", "try_divide", "split"],
        ),
    ];
    for (warehouse, names) in has {
        for name in names {
            assert!(
                warehouse.is_builtin_function(name),
                "{warehouse:?} has {name}"
            );
        }
    }
    // Another warehouse's built-in is no built-in here: a function of that name is the
    // project's own.
    let lacks = [
        (
            Postgres,
            &["split", "safe_divide", "iff", "named_struct"][..],
        ),
        (Redshift, &["levenshtein", "split", "safe_divide"]),
        (Snowflake, &["safe_divide", "named_struct"]),
        (BigQuery, &["iff", "div0", "named_struct", "levenshtein"]),
        (Databricks, &["safe_divide", "div0", "complete"]),
    ];
    for (warehouse, names) in lacks {
        for name in names {
            assert!(
                !warehouse.is_builtin_function(name),
                "{warehouse:?} lacks {name}"
            );
            assert!(is_builtin_function(name), "some warehouse has {name}");
        }
    }

    // Through a build: unsaid, every warehouse's count; said, its own.
    let models = [(
        "m",
        "select split(x, ','), safe_divide(x, y), iff(x > 0, 1, 0), upper(x), \
                st_distance(x, y) from up",
    )];
    assert!(unknown(&models, Reading::new(Folding::Lower)).is_empty());
    let on = |w| {
        unknown(&models, Reading::of_warehouse(w))
            .into_iter()
            .map(|(_, f)| f)
            .collect::<Vec<_>>()
    };
    assert_eq!(on(Postgres), ["split", "safe_divide", "iff"]);
    assert_eq!(on(Snowflake), ["SAFE_DIVIDE"]);
    assert_eq!(on(BigQuery), ["iff"]);
}

#[test]
fn a_call_with_a_schema_is_built_in_only_where_the_warehouse_keeps_them() {
    use Warehouse::*;
    let models = [(
        "m",
        "select pg_catalog.lower(x), analytics.split(x, ','), analytics.lower(x), \
                extensions.uuid_generate_v4(), public.st_distance(x, y), safe.substr(x, 1), \
                safe.net.host(x), snowflake.cortex.complete('m', x), system.builtin.abs(x), \
                myproject.net.lower(x), main.builtin.abs(x), analytics.unnest(y) from up",
    )];
    let unknown_on = |reading: Reading| -> Vec<String> {
        unknown(&models, reading)
            .into_iter()
            .map(|(_, f)| f)
            .collect()
    };
    // PostgreSQL keeps its own in pg_catalog, and an extension's are wherever it was
    // installed. A set-returning name returns rows under any schema.
    assert_eq!(
        unknown_on(Reading::of_warehouse(Postgres)),
        [
            "analytics.split",
            "analytics.lower",
            "safe.substr",
            "safe.net.host",
            "snowflake.cortex.complete",
            "system.builtin.abs",
            "myproject.net.lower",
            "main.builtin.abs",
        ]
    );
    // BigQuery under its namespaces, named in full: `myproject.net` is a project's
    // dataset of that name. An extension is PostgreSQL's alone.
    assert_eq!(
        unknown_on(Reading::of_warehouse(BigQuery)),
        [
            "pg_catalog.lower",
            "analytics.split",
            "analytics.lower",
            "extensions.uuid_generate_v4",
            "public.st_distance",
            "snowflake.cortex.complete",
            "system.builtin.abs",
            "myproject.net.lower",
            "main.builtin.abs",
        ]
    );
    // Snowflake under its SNOWFLAKE database, Databricks in system.builtin, named in
    // full: `main.builtin` is a catalog's schema of that name.
    assert!(!unknown_on(Reading::of_warehouse(Snowflake))
        .contains(&"SNOWFLAKE.CORTEX.COMPLETE".to_string()));
    let databricks = unknown_on(Reading::of_warehouse(Databricks));
    assert!(!databricks.contains(&"system.builtin.abs".to_string()));
    assert!(databricks.contains(&"main.builtin.abs".to_string()));
    // Unsaid: wherever any warehouse keeps it. A schema the project made is still its
    // own, whatever the function's name.
    assert_eq!(
        unknown_on(Reading::new(Folding::AsWritten)),
        [
            "analytics.split",
            "analytics.lower",
            "myproject.net.lower",
            "main.builtin.abs"
        ]
    );
    // Declared, it is known under any schema.
    assert!(
        unknown_on(Reading::of_warehouse(Postgres).with_scalar_functions(["split", "lower"]))
            .iter()
            .all(|f| !f.starts_with("analytics."))
    );
}

// ---- undeclared tables: a typo'd reference is not an external table ----------

fn pairs(models: &[(&str, &str)]) -> Vec<(String, String)> {
    models
        .iter()
        .map(|(n, sql)| (n.to_string(), sql.to_string()))
        .collect()
}

/// `(model, table, candidates)` for every undeclared table, lenient build.
fn undeclared(
    sources: &[(&str, &[&str])],
    models: &[(&str, &str)],
) -> Vec<(String, String, Vec<String>)> {
    build_project_with(&pairs(models), &cat(sources), Undeclared::External)
        .unwrap()
        .undeclared
        .into_iter()
        .map(|u| (u.model, u.table, u.candidates))
        .collect()
}

fn refused(sources: &[(&str, &[&str])], models: &[(&str, &str)]) -> UndeclaredTables {
    let err = build_project_with(&pairs(models), &cat(sources), Undeclared::Refuse).unwrap_err();
    err.downcast::<UndeclaredTables>()
        .unwrap_or_else(|e| panic!("not an UndeclaredTables refusal: {e:#}"))
}

#[test]
fn a_misspelled_model_is_refused_with_the_model_it_meant() {
    // The shortfall exactly: `stgg` was an external table, so `mart` had no edge to
    // `stg` and the two ran side by side.
    let models = [("stg", "select a from raw"), ("mart", "select a from stgg")];
    let lenient = build_project(&pairs(&models), &cat(&[("raw", &["a"])])).unwrap();
    assert!(
        lenient.get("mart").unwrap().depends_on.is_empty(),
        "the hazard this guards"
    );

    let err = refused(&[("raw", &["a"])], &models);
    assert_eq!(
        err.0,
        vec![UndeclaredTable {
            model: "mart".into(),
            table: "stgg".into(),
            candidates: vec!["stg".into()],
        }]
    );
    let text = err.to_string();
    assert!(
        text.starts_with("model `mart` reads `stgg`, which is neither a model nor a declared source: did you mean `stg`?"),
        "got: {text}"
    );
}

#[test]
fn the_lenient_build_reports_what_the_strict_one_refuses() {
    let models = [("stg", "select a from raw"), ("mart", "select a from stgg")];
    let built = build_project_with(
        &pairs(&models),
        &cat(&[("raw", &["a"])]),
        Undeclared::External,
    )
    .unwrap();
    assert_eq!(built.project.names().count(), 2);
    assert_eq!(built.undeclared.len(), 1);
    assert_eq!(built.undeclared[0].candidates, vec!["stg".to_string()]);
}

#[test]
fn models_and_declared_sources_are_not_undeclared() {
    let none = undeclared(
        &[("raw", &["a"]), ("events", &[])],
        &[
            ("stg", "select a from raw join events using (a)"),
            // Unquoted names fold; a schema does not hide the model.
            ("m1", "select a from STG"),
            ("m2", "select a from analytics.stg"),
            ("m3", "select a from \"db\".\"public\".raw"),
        ],
    );
    assert!(none.is_empty(), "got: {none:?}");
}

#[test]
fn each_undeclared_table_is_named_once_per_model_as_written() {
    let got = undeclared(
        &[],
        &[
            (
                "a",
                "select x from raw.events e join raw.events f using (x)",
            ),
            ("b", "select x from raw.events"),
        ],
    );
    assert_eq!(
        got,
        vec![
            ("a".into(), "raw.events".into(), vec![]),
            ("b".into(), "raw.events".into(), vec![]),
        ]
    );
}

#[test]
fn a_cte_is_not_a_table_where_sql_resolves_the_name_to_it() {
    let none = undeclared(
        &[("raw", &["x"])],
        &[
            ("top", "with t as (select x from raw) select x from t"),
            ("nested", "select x from (with t as (select x from raw) select x from t) s"),
            ("in_where", "select x from raw where x in (with t as (select x from raw) select x from t)"),
            // A query nested in a later CTE's body sees the earlier CTEs.
            ("later", "with a as (select x from raw), b as (select x from (select x from a) s) select x from b"),
            ("outer", "with a as (select x from raw) select x from (select x from a) s"),
            ("recursive", "with recursive r as (select x from raw union all select x from r) select x from r"),
        ],
    );
    assert!(none.is_empty(), "got: {none:?}");
}

#[test]
fn a_cte_does_not_hide_a_table_where_sql_reads_the_table() {
    let got = undeclared(
        &[],
        &[
            // The import CTE: its own body reads the real `orders`.
            (
                "import",
                "with orders as (select id from orders) select id from orders",
            ),
            // A non-recursive CTE cannot see the CTEs after it.
            (
                "ahead",
                "with a as (select x from b), b as (select 1 as x) select x from a",
            ),
            // A nested CTE is not visible to the outer query.
            (
                "escaped",
                "select x from (with t as (select 1 as x) select x from t) s join t using (x)",
            ),
            // A qualified name is never a CTE.
            ("qualified", "with t as (select 1 as x) select x from s.t"),
        ],
    );
    let tables: Vec<(&str, &str)> = got
        .iter()
        .map(|(m, t, _)| (m.as_str(), t.as_str()))
        .collect();
    assert_eq!(
        tables,
        vec![
            ("import", "orders"),
            ("ahead", "b"),
            ("escaped", "t"),
            ("qualified", "s.t")
        ]
    );
}

#[test]
fn every_place_a_table_can_be_read_is_checked() {
    let got = undeclared(
        &[("raw", &["x"])],
        &[
            (
                "subquery",
                "select x from raw where x in (select x from stgg)",
            ),
            (
                "exists",
                "select x from raw where exists (select 1 from stgg)",
            ),
            ("union", "select x from raw union all select x from stgg"),
            ("join", "select raw.x from raw join stgg on raw.x = stgg.x"),
            ("scalar", "select (select max(x) from stgg) as m from raw"),
        ],
    );
    let models: Vec<&str> = got.iter().map(|(m, _, _)| m.as_str()).collect();
    assert_eq!(
        models,
        vec!["subquery", "exists", "union", "join", "scalar"]
    );
}

#[test]
fn a_table_function_is_not_a_table() {
    let none = undeclared(&[], &[("g", "select x from generate_series(1, 3) as g(x)")]);
    assert!(none.is_empty(), "got: {none:?}");
}

#[test]
fn every_undeclared_table_is_refused_at_once() {
    let err = refused(
        &[],
        &[
            ("stg", "select 1 as a"),
            ("m1", "select a from stgg"),
            ("m2", "select a from sgt join raw_users using (a)"),
        ],
    );
    assert_eq!(err.0.len(), 3);
    let text = err.to_string();
    assert!(
        text.starts_with("3 tables are neither models nor declared sources:"),
        "got: {text}"
    );
    assert!(text.contains("\n  model `m2` reads `sgt`, which is neither a model nor a declared source: did you mean `stg`?"));
    assert!(text.contains(
        "\n  model `m2` reads `raw_users`, which is neither a model nor a declared source\n"
    ));
    assert!(
        text.ends_with("an empty column list declares it without its columns)"),
        "got: {text}"
    );
}

#[test]
fn an_empty_column_list_declares_a_source_whose_columns_are_unknown() {
    let sources = cat(&[("events", &[])]);
    let built = build_project_with(
        &pairs(&[("m", "select user_id from events")]),
        &sources,
        Undeclared::Refuse,
    )
    .unwrap();
    // Unknown columns, so nothing about `user_id` is proven: the safe answer.
    assert!(built.project.get("m").unwrap().columns[0]
        .upstream
        .is_empty());

    // And `*` over it is refused, never expanded to no columns at all.
    let err = build_project(&pairs(&[("m", "select * from events")]), &sources).unwrap_err();
    assert!(
        format!("{err:#}").contains("schema is unknown"),
        "got: {err:#}"
    );
}

#[test]
fn a_whole_row_passed_to_a_function_reads_every_column() {
    let sources = Catalog::from([("t".to_string(), vec!["id".to_string(), "x".to_string()])]);
    for sql in [
        "select t.id, row_to_json(t.*) as j from t",
        "select t.id, to_json(t) as j from t",
        "select t.id, hash(*) as j from t",
        "select t.id, count(t.*) as j from t group by t.id",
    ] {
        let built = build_project(&pairs(&[("m", sql)]), &sources).unwrap();
        let j = &built.get("m").unwrap().columns[1];
        // An empty `upstream` is lineage unknown, which the planner reads as every
        // column of every relation the model reads (`freshet_core::Column`).
        assert!(j.upstream.is_empty(), "{sql}: {:?}", j.upstream);
    }
    // `count(*)` reads no value: it depends on the rows alone.
    let built = build_project(
        &pairs(&[("m", "select t.id, count(*) as n from t group by t.id")]),
        &sources,
    )
    .unwrap();
    assert!(!built.get("m").unwrap().columns[1].upstream.is_empty());
}

#[test]
fn star_over_a_model_with_no_derivable_columns_still_expands_to_none() {
    // An empty list means "declared without its columns" only for a source, which
    // someone wrote down. A model whose columns cannot be derived (a VALUES body) is
    // the planner's own reading, and `*` over it expands to nothing, as it always did.
    let built = build_project(
        &pairs(&[("v", "values (1, 2)"), ("m", "select * from v")]),
        &Catalog::new(),
    )
    .expect("a model with no derivable columns is not a source to declare");
    assert!(built.get("m").unwrap().columns.is_empty());
    assert_eq!(built.get("m").unwrap().depends_on, ["v"]);
}

#[test]
fn candidates_are_the_closest_names_ignoring_case_and_at_most_three() {
    let got = undeclared(
        &[("orders", &["a"]), ("order_items", &["a"])],
        &[
            ("ordrs", "select 1 as a"),
            ("Orderz", "select 1 as a"),
            ("odrers", "select 1 as a"),
            ("ordersx", "select 1 as a"),
            ("m", "select a from \"ORDERS\""),
            ("n", "select a from xyz"),
        ],
    );
    assert_eq!(got.len(), 2, "got: {got:?}");
    // A quoted name does not fold, but case is still the likeliest typo. The
    // fourth name, one edit away like the rest, is left out; `order_items`, more
    // than one edit away, is never in.
    assert_eq!(got[0].1, "\"ORDERS\"");
    assert_eq!(
        got[0].2,
        vec!["orders".to_string(), "Orderz".into(), "odrers".into()]
    );
    assert_eq!(got[1].2, Vec::<String>::new());
}

fn edits(a: &str, b: &str, bound: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    edits_within(&a, &b, bound)
}

#[test]
fn the_index_finds_every_name_one_edit_away_and_no_other() {
    // Every one-edit change of `orders`, and a few two-edit ones.
    let base = "orders";
    let mut near: BTreeSet<String> = BTreeSet::new();
    let chars: Vec<char> = base.chars().collect();
    for i in 0..=chars.len() {
        for c in ['x', 'r', 'S'] {
            let mut ins = chars.clone();
            ins.insert(i, c);
            near.insert(ins.into_iter().collect());
        }
        if i < chars.len() {
            let mut del = chars.clone();
            del.remove(i);
            near.insert(del.iter().collect());
            let mut sub = chars.clone();
            sub[i] = 'q';
            near.insert(sub.into_iter().collect());
        }
        if i + 1 < chars.len() {
            let mut swap = chars.clone();
            swap.swap(i, i + 1);
            near.insert(swap.into_iter().collect());
        }
    }
    let far = ["ordxrsx", "osdxrs", "redros", "ord", "order_items"].map(String::from);
    let names: Vec<String> = near.iter().chain(&far).cloned().collect();
    let index = Spellings::of(names.iter());
    // The lookup returns at most three, so ask from each name's side instead.
    for name in &near {
        assert_eq!(
            Spellings::of(std::iter::once(name)).within_one_edit(base),
            vec![name.clone()],
            "{name}"
        );
    }
    for name in &far {
        assert!(
            Spellings::of(std::iter::once(name))
                .within_one_edit(base)
                .is_empty(),
            "{name}"
        );
    }
    assert_eq!(index.within_one_edit(base).len(), 3);
}

#[test]
fn edit_distance_counts_an_adjacent_swap_as_one_edit() {
    assert_eq!(edits("stg", "sgt", 1), Some(1));
    assert_eq!(edits("stg", "stgg", 1), Some(1));
    assert_eq!(edits("stg", "stg", 1), Some(0));
    assert_eq!(edits("foo", "bar", 1), None);
    assert_eq!(edits("ab", "abcd", 1), None);
    assert_eq!(edits("kitten", "sitting", 3), Some(3));
    assert_eq!(edits("kitten", "sitting", 2), None);
    assert_eq!(edits("", "ab", 2), Some(2));
    assert_eq!(edits("ab", "", 2), Some(2));
    assert_eq!(
        edits("ca", "abc", 3),
        Some(3),
        "optimal string alignment, not Damerau"
    );
}

/// The banded, early-exit distance agrees with the full table on every pair of
/// short strings over a small alphabet, at every bound.
#[test]
fn edit_distance_agrees_with_the_full_table() {
    fn full(a: &[char], b: &[char]) -> usize {
        let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for (i, row) in d.iter_mut().enumerate() {
            row[0] = i;
        }
        for (j, cell) in d[0].iter_mut().enumerate() {
            *cell = j;
        }
        for i in 1..=a.len() {
            for j in 1..=b.len() {
                let cost = usize::from(a[i - 1] != b[j - 1]);
                d[i][j] = (d[i - 1][j] + 1)
                    .min(d[i][j - 1] + 1)
                    .min(d[i - 1][j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
                }
            }
        }
        d[a.len()][b.len()]
    }
    let mut words: Vec<Vec<char>> = vec![vec![]];
    for _ in 0..4 {
        let longer: Vec<Vec<char>> = words
            .iter()
            .filter(|w| w.len() == words.last().unwrap().len())
            .flat_map(|w| "abc".chars().map(move |c| [w.clone(), vec![c]].concat()))
            .collect();
        words.extend(longer);
    }
    for a in &words {
        for b in &words {
            let d = full(a, b);
            for bound in 1..=3 {
                assert_eq!(
                    edits_within(a, b, bound),
                    (d <= bound).then_some(d),
                    "{a:?} {b:?} {bound}"
                );
            }
        }
    }
}

/// `undeclared_in` gives a model the build's own answer, for every model or for a few:
/// what the daemon's incremental reparse relies on to check only the models it parsed.
#[test]
fn undeclared_in_answers_for_a_model_as_the_build_does() {
    let sources = cat(&[("raw", &["a"]), ("events", &[])]);
    let models = pairs(&[
        ("stg", "select a from raw join events using (a)"),
        // A typo one edit from a model, and one from a source.
        ("mart", "select a from stgg join rawx using (a)"),
        // Folding, schemas and quoting, as the build resolves them.
        ("m1", "select a from STG join analytics.mart using (a)"),
        ("m2", "select a from \"Stg\""),
        // CTEs scoped as SQL scopes them: the import CTE reads the model it shadows,
        // a later CTE hides nothing from an earlier one, a nested CTE only its query.
        ("m3", "with stg as (select a from stg), x as (select a from y), y as (select a from stg) select a from x"),
        ("m4", "select a from (with t as (select a from raw) select a from t) s join t using (a)"),
        ("m5", "select a from nowhere_close_to_anything"),
    ]);
    let names: BTreeSet<String> = models.iter().map(|(n, _)| n.clone()).collect();
    let whole = build_project_with(&models, &sources, Undeclared::External)
        .unwrap()
        .undeclared;
    let found: Vec<(&str, &str)> = whole
        .iter()
        .map(|u| (u.model.as_str(), u.table.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("mart", "stgg"),
            ("mart", "rawx"),
            ("m2", "\"Stg\""),
            ("m3", "y"),
            ("m4", "t"),
            ("m5", "nowhere_close_to_anything"),
        ],
        "the project exercises every case: {whole:?}"
    );

    let all: Vec<(&str, &str)> = models
        .iter()
        .map(|(n, s)| (n.as_str(), s.as_str()))
        .collect();
    assert_eq!(
        undeclared_in(&all, &names, &sources, Folding::AsWritten).unwrap(),
        whole
    );

    // A few models, in the order given: each one's entries, and only those.
    let some = [all[5], all[1]];
    let want: Vec<UndeclaredTable> = ["m4", "mart"]
        .iter()
        .flat_map(|m| whole.iter().filter(move |u| u.model == *m).cloned())
        .collect();
    assert_eq!(
        undeclared_in(&some, &names, &sources, Folding::AsWritten).unwrap(),
        want
    );
    assert_eq!(
        undeclared_in(&[all[0]], &names, &sources, Folding::AsWritten).unwrap(),
        vec![]
    );

    let err = undeclared_in(
        &[("broken", "select from")],
        &names,
        &sources,
        Folding::AsWritten,
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("parsing model `broken`"),
        "{err:#}"
    );
}

// ---- identifier folding ----------------------------------------------------

fn respelled(folding: Folding, ident: Ident) -> (Option<char>, String) {
    let mut ident = ident;
    folding.respell(&mut ident);
    (ident.quote_style, ident.value)
}

#[test]
fn a_name_is_respelled_as_the_warehouse_resolves_it() {
    let bare = |v: &str| Ident::new(v);
    let quoted = |v: &str| Ident::with_quote('"', v);
    let same = |v: &str| (None, v.to_string());
    let exact = |v: &str| (Some('"'), v.to_string());

    // PostgreSQL: an unquoted name means its lower case, a quoted one is exact.
    let pg = Folding::Lower;
    assert_eq!(respelled(pg, bare("Order_ID")), same("order_id"));
    assert_eq!(respelled(pg, quoted("order_id")), same("order_id"));
    assert_eq!(respelled(pg, quoted("Order_ID")), exact("Order_ID"));

    // Snowflake: an unquoted name means its upper case, and is spelled so: the name it
    // stores. A quoted lower-case name is another one, and spelled apart.
    let sf = Folding::Upper;
    assert_eq!(respelled(sf, bare("Order_ID")), same("ORDER_ID"));
    assert_eq!(respelled(sf, quoted("ORDER_ID")), same("ORDER_ID"));
    assert_eq!(respelled(sf, quoted("order_id")), exact("order_id"));

    // A name that unquoted would print as something else keeps its quotes: an
    // expression's text, a value, a word the parser reads as a call.
    for f in [pg, sf] {
        for name in ["a + b", "1st", "null", "True", "current_date", "USER"] {
            assert_eq!(respelled(f, quoted(name)), exact(name), "{f:?} {name}");
        }
    }
    assert_eq!(respelled(pg, quoted("_a$1")), same("_a$1"));
    assert_eq!(respelled(sf, quoted("_A$1")), same("_A$1"));

    // Any quote is a quote; a name outside ASCII, and every name as written, stay.
    assert_eq!(respelled(pg, Ident::with_quote('`', "id")), same("id"));
    assert_eq!(respelled(pg, bare("Größe")), same("Größe"));
    assert_eq!(respelled(pg, quoted("Größe")), exact("Größe"));
    assert_eq!(respelled(Folding::AsWritten, bare("ID")), same("ID"));

    // Respelling twice is respelling once.
    for f in [pg, sf] {
        for i in [
            bare("Id"),
            quoted("id"),
            quoted("ID"),
            quoted("Id"),
            quoted("a + b"),
            quoted("null"),
        ] {
            let once = respelled(f, i);
            assert_eq!(
                respelled(
                    f,
                    Ident {
                        value: once.1.clone(),
                        quote_style: once.0
                    }
                ),
                once
            );
        }
    }

    // A catalog's bare name is read as unquoted.
    assert_eq!(pg.column("Amount"), "amount");
    assert_eq!(sf.column("amount"), "AMOUNT");
    assert_eq!(sf.column("a b"), "a b");
    assert_eq!(Folding::AsWritten.column("Amount"), "Amount");

    assert_eq!(Folding::of_warehouse("postgres"), Some(Folding::Lower));
    assert_eq!(Folding::of_warehouse("Redshift"), Some(Folding::Lower));
    assert_eq!(Folding::of_warehouse("snowflake"), Some(Folding::Upper));
    assert_eq!(Folding::of_warehouse("bigquery"), Some(Folding::AsWritten));
    assert_eq!(
        Folding::of_warehouse("databricks"),
        Some(Folding::AsWritten)
    );
    assert_eq!(Folding::of_warehouse("postgress"), None);
    assert!(Folding::WAREHOUSES
        .iter()
        .all(|w| Folding::of_warehouse(w).is_some()));
    // One name for each warehouse, in the same order, read in any case.
    assert_eq!(Folding::WAREHOUSES, Warehouse::ALL.map(Warehouse::name));
    for w in Warehouse::ALL {
        assert_eq!(Warehouse::named(&w.name().to_uppercase()), Some(w));
        let reading = Reading::of_warehouse(w);
        assert_eq!((reading.folding, reading.warehouse), (w.folding(), Some(w)));
    }
    assert_eq!(Warehouse::named("postgress"), None);
}

fn folded(folding: Folding, sql: &str) -> String {
    let mut q = parse_single_query(sql).unwrap();
    folding.fold(&mut q);
    q.to_string()
}

#[test]
fn a_query_is_folded_wherever_it_names_something() {
    let sql = r#"WITH "Base" (A, "B") AS (SELECT ID, Amount AS "Total" FROM Raw.Orders AS O)
        SELECT b.A, COUNT(*) OVER W AS N, Base.* FROM "base" AS b JOIN Other USING (ID)
        WHERE EXISTS (SELECT 1 FROM Third T WHERE T.Id = b.A) WINDOW W AS (ORDER BY b.A)"#;
    assert_eq!(
        folded(Folding::Lower, sql),
        r#"WITH "Base" (a, "B") AS (SELECT id, amount AS "Total" FROM raw.orders AS o) SELECT b.a, count(*) OVER w AS n, base.* FROM base AS b JOIN other USING(id) WHERE EXISTS (SELECT 1 FROM third AS t WHERE t.id = b.a) WINDOW w AS (ORDER BY b.a)"#
    );
    // Strings, and the case of a keyword, are not names.
    assert_eq!(
        folded(Folding::Lower, "select 'ABC' as X from T"),
        "SELECT 'ABC' AS x FROM t"
    );
    // Folded, a name never prints as an expression it is not: `"a + b"` is a column.
    assert_eq!(
        folded(
            Folding::Lower,
            r#"select "a + b" as x, a + b as y, "null" as z, null as w, "current_date" as v, current_date as u from t"#
        ),
        r#"SELECT "a + b" AS x, a + b AS y, "null" AS z, NULL AS w, "current_date" AS v, CURRENT_DATE AS u FROM t"#
    );
    // The columns `*`'s options name are names too.
    assert_eq!(
        folded(
            Folding::Lower,
            "select * exclude (ID) rename (A as B), T.* replace (X as Y) from T"
        ),
        "SELECT * EXCLUDE (id) RENAME (a AS b), t.* REPLACE (x AS y) FROM t"
    );
    assert_eq!(
        folded(Folding::AsWritten, sql),
        parse_single_query(sql).unwrap().to_string()
    );
}

fn folded_build(folding: Folding, sources: &[(&str, &[&str])], models: &[(&str, &str)]) -> Built {
    build_project_taking(
        &pairs(models),
        &cat(sources),
        Some(Undeclared::External),
        folding,
        |_, _| {},
    )
    .unwrap()
}

fn names(project: &Project, model: &str) -> Vec<String> {
    project
        .get(model)
        .unwrap()
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect()
}

#[test]
fn a_folded_build_names_columns_as_the_warehouse_does() {
    let raw: &[(&str, &[&str])] = &[("raw_orders", &["id", "amount"])];
    let models = [
        (
            "stg",
            r#"select ID, "amount", amount as "Amount" from RAW_ORDERS"#,
        ),
        ("mart", r#"select Id, "Amount" from STG"#),
    ];
    let pg = folded_build(Folding::Lower, raw, &models);
    assert_eq!(names(&pg.project, "stg"), ["id", "amount", "Amount"]);
    assert_eq!(pg.project.get("mart").unwrap().depends_on, ["stg"]);
    assert_eq!(
        refs(col(&pg.project.get("mart").unwrap().columns, "Amount")),
        [("stg".into(), "Amount".into())]
    );
    assert!(pg.undeclared.is_empty());

    // As written, the build keeps the spelling it was given.
    let written = folded_build(Folding::AsWritten, raw, &models);
    assert_eq!(names(&written.project, "stg"), ["ID", "amount", "Amount"]);
}

#[test]
fn a_quoted_name_reads_a_model_only_where_the_warehouse_folds_to_it() {
    // `"STG"` is the model `stg` on Snowflake, which folds `stg` to `STG`, and an
    // undeclared table on PostgreSQL, which folds it to `stg`.
    let models = [("stg", "select 1 as a"), ("mart", r#"select a from "STG""#)];
    let sf = folded_build(Folding::Upper, &[], &models);
    assert_eq!(sf.project.get("mart").unwrap().depends_on, ["stg"]);
    assert!(sf.undeclared.is_empty());
    let pg = folded_build(Folding::Lower, &[], &models);
    assert!(pg.project.get("mart").unwrap().depends_on.is_empty());
    assert_eq!(
        pg.undeclared
            .iter()
            .map(|u| u.table.as_str())
            .collect::<Vec<_>>(),
        [r#""STG""#]
    );
    assert_eq!(
        undeclared_in(
            &[("mart", r#"select a from "STG""#)],
            &known(&["stg", "mart"]),
            &cat(&[]),
            Folding::Upper
        )
        .unwrap(),
        []
    );

    // A catalog's names are read as given, so a source's are folded first.
    let mut catalog = cat(&[("stg", &["a"])]);
    Folding::Upper.fold_catalog(&mut catalog);
    let l = analyze_with(
        r#"select a from "STG""#,
        &known(&["stg"]),
        &catalog,
        Folding::Upper,
    )
    .unwrap();
    assert_eq!(l.depends_on, ["stg"]);
    assert_eq!(refs(col(&l.columns, "A")), [("stg".into(), "A".into())]);
}

#[test]
fn names_snowflake_keeps_apart_stay_apart() {
    // `FOO` is Snowflake's `FOO`, `"foo"` its `foo`: two columns, which a folding
    // that spelled both `foo` would read as one, and the filter as reading `id`.
    let t: &[(&str, &[&str])] = &[("t", &["id", "flag"])];
    let sql = r#"with c as (select id as FOO, flag as "foo" from t)
        select FOO as result from c where "foo" > 0"#;
    let sf = folded_build(Folding::Upper, t, &[("m", sql)]);
    let mut read = refs(col(&sf.project.get("m").unwrap().columns, "RESULT"));
    read.sort();
    assert_eq!(
        read,
        [("t".into(), "FLAG".into()), ("t".into(), "ID".into())]
    );

    // A CTE named `FOO` does not hide the model `"foo"` reads.
    let models = [
        ("foo", "select 1 as a"),
        ("m", r#"with FOO as (select 2 as a) select a from "foo""#),
    ];
    let sf = folded_build(Folding::Upper, &[], &models);
    assert_eq!(sf.project.get("m").unwrap().depends_on, ["foo"]);
}

#[test]
fn a_folded_name_reads_every_model_spelled_like_it() {
    // Which of `STG` and `stg` the warehouse stores as `stg` is the runner's choice,
    // so a folded `STG` may read either; as written, the exact one.
    let models = [
        ("STG", "select 1 as a"),
        ("stg", "select 1 as a"),
        ("mart", "select 1 as a from STG"),
    ];
    let pg = folded_build(Folding::Lower, &[], &models);
    assert_eq!(pg.project.get("mart").unwrap().depends_on, ["STG", "stg"]);
    let written = folded_build(Folding::AsWritten, &[], &models);
    assert_eq!(written.project.get("mart").unwrap().depends_on, ["STG"]);
}

#[test]
fn star_options_read_names_as_the_warehouse_does() {
    let models = [
        ("stg", "select 1 as id, 2 as value, 3 as other"),
        ("dropped", "select * exclude (ID) from stg"),
        ("replaced", "select * replace (OTHER as VALUE) from stg"),
        ("renamed", "select * rename (VALUE as V) from stg"),
    ];
    let pg = folded_build(Folding::Lower, &[], &models);
    assert_eq!(names(&pg.project, "dropped"), ["value", "other"]);
    assert_eq!(
        refs(col(&pg.project.get("replaced").unwrap().columns, "value")),
        [("stg".into(), "other".into())]
    );
    assert_eq!(names(&pg.project, "renamed"), ["id", "v", "other"]);
}

// ---- volatile functions ------------------------------------------------------

/// The names of `sql`'s volatile columns, over `up(x, y)`.
fn volatile_over_up(sql: &str) -> Vec<String> {
    let catalog = cat(&[("up", &["x", "y"])]);
    let l = analyze(sql, &known(&["up"]), &catalog).unwrap();
    l.columns
        .iter()
        .filter(|c| c.volatile)
        .map(|c| c.name.clone())
        .collect()
}

#[test]
fn a_column_that_calls_a_volatile_function_is_volatile() {
    let catalog = cat(&[("up", &["x", "y"])]);
    let sql = "select x, y + random() as c, coalesce(y, now()) as t, \
               current_timestamp as loaded_at, gen_random_uuid() as id from up";
    let l = analyze(sql, &known(&["up"]), &catalog).unwrap();
    let volatile: Vec<&str> = l
        .columns
        .iter()
        .filter(|c| c.volatile)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(volatile, ["c", "t", "loaded_at", "id"]);
    // The call is no column: what the column reads is unchanged.
    assert_eq!(refs(col(&l.columns, "c")), [("up".into(), "y".into())]);
    assert_eq!(
        refs(col(&l.columns, "loaded_at")),
        [("up".into(), "x".into())]
    );
}

#[test]
fn volatility_travels_where_a_value_goes() {
    // Through a CTE, a derived table, a scalar subquery and a union branch; a sibling
    // that reads none of it stays deterministic.
    assert_eq!(
        volatile_over_up("with s as (select x, random() as r from up) select x, r from s"),
        ["r"]
    );
    assert_eq!(
        volatile_over_up("select d.r from (select x, random() as r from up) d"),
        ["r"]
    );
    assert_eq!(
        volatile_over_up("select x, (select max(y) from up where random() > 0.5) as m from up"),
        ["m"]
    );
    assert_eq!(
        volatile_over_up("select x as a, y as b from up union all select random(), y from up"),
        ["a"]
    );
    // How many rows a volatile column has is not volatile.
    assert!(
        volatile_over_up("select count(*) as n from (select random() as r from up) s").is_empty()
    );
}

#[test]
fn a_volatile_choice_of_rows_makes_every_column_volatile() {
    assert_eq!(
        volatile_over_up("select x, y from up where random() < 0.5"),
        ["x", "y"]
    );
    assert_eq!(
        volatile_over_up("select x from up where y > current_date - 7"),
        ["x"]
    );
    assert_eq!(
        volatile_over_up("select x from up order by random() limit 10"),
        ["x"]
    );
    assert_eq!(
        volatile_over_up("select x from up limit floor(random() * 10)"),
        ["x"]
    );
    assert_eq!(
        volatile_over_up("select x from up join (select random() as r) s on s.r < 0.5"),
        ["x"]
    );
    // Order alone keeps the same rows.
    assert!(volatile_over_up("select x from up order by random()").is_empty());
}

#[test]
fn a_column_analysis_cannot_prove_is_volatile_when_the_query_calls_one() {
    // A table function: nothing through it is proven, so neither is what `r` reads.
    assert_eq!(
        volatile_over_up("select t.v, random() as r from generate_series(1, 3) t(v)"),
        ["v", "r"]
    );
    assert!(volatile_over_up("select t.v from generate_series(1, 3) t(v)").is_empty());
}

#[test]
fn volatile_functions_by_name_and_form() {
    for sql in [
        "select RANDOM() as v from up",
        "select pg_catalog.random() as v from up",
        "select unix_timestamp() as v from up",
        "select uuid_string() as v from up",
        "select dbms_random.value() as v from up",
        "select sysdate as v from up",
        "select localtimestamp as v from up",
        "select nextval('ids') as v from up",
        "select currval('ids') as v from up",
        "select uuidv7() as v from up",
        "select array_shuffle(array[x, y]) as v from up",
        // Today's age of `y`, which grows by a day every day.
        "select age(y) as v from up",
    ] {
        assert_eq!(volatile_over_up(sql), ["v"], "{sql}");
    }
    for sql in [
        "select unix_timestamp(y) as v from up",
        "select uuid_string(x, y) as v from up",
        "select age(x, y) as v from up",
        "select x + y as v from up",
        r#"select "sysdate" as v from (select x as sysdate from up) s"#,
    ] {
        assert!(volatile_over_up(sql).is_empty(), "{sql}");
    }
    // A bare word that is also a column keeps the column among what it reads.
    let catalog = cat(&[("up", &["x", "sysdate"])]);
    let l = analyze("select sysdate as v from up", &known(&["up"]), &catalog).unwrap();
    assert!(l.columns[0].volatile);
    assert_eq!(refs(&l.columns[0]), [("up".into(), "sysdate".into())]);
}

#[test]
fn a_string_that_reads_the_clock_is_volatile() {
    for sql in [
        "select 'today'::date as v from up",
        "select cast('NOW' as timestamp) as v from up",
        "select timestamp 'now' as v from up",
        "select date 'yesterday' as v from up",
        "select timestamp with time zone 'tomorrow 10:00 UTC' as v from up",
        "select ' Today '::varchar::date as v from up",
        "select y - '10:00 today'::timestamp as v from up",
        "select $$now$$::time as v from up",
        "select E'tomorrow'::date as v from up",
    ] {
        assert_eq!(volatile_over_up(sql), ["v"], "{sql}");
    }
    // Compared with a date column, a string is read as a date without a cast, and the
    // rows it keeps change every day.
    assert_eq!(
        volatile_over_up("select x from up where y >= 'today'"),
        ["x"]
    );
    // The other special inputs are constants, as is a string that holds the word only
    // inside another.
    for sql in [
        "select 'epoch'::timestamp as v from up",
        "select 'infinity'::date as v from up",
        "select 'allballs'::time as v from up",
        "select date '2026-12-11' as v from up",
        "select 'nowhere' as v from up",
        "select to_char(y, 'Day') as v from up",
        "select x from up where y >= current_setting('nowadays')::date",
    ] {
        assert!(volatile_over_up(sql).is_empty(), "{sql}");
    }
    // A label that only looks like the clock counts too: a rebuild too many.
    assert_eq!(
        volatile_over_up("select x, 'today' as label from up"),
        ["label"]
    );
}

#[test]
fn a_folded_build_finds_volatile_functions_in_any_case() {
    let sf = folded_build(
        Folding::Upper,
        &[("up", &["x"])],
        &[("m", "select x, random() as r, current_date as d from up")],
    );
    let m = sf.project.get("m").unwrap();
    let volatile: Vec<&str> = m.volatile_columns().collect();
    assert_eq!(volatile, ["R", "D"]);
}

#[test]
fn a_rebuild_redraws_a_volatile_column_its_change_did_not_reach() {
    let models = pairs(&[
        ("stg", "select x, y + random() as c from up"),
        ("reads_x", "select x from stg"),
        ("reads_c", "select c from stg"),
    ]);
    let project = build_project(&models, &cat(&[("up", &["x", "y"])])).unwrap();
    // `stg` is redefined and proven to change `x` alone: `c` is redrawn anyway.
    let changed = BTreeMap::from([("stg".to_string(), BTreeSet::from(["x".to_string()]))]);
    assert_eq!(
        plan_backfill(&project, &changed).models,
        ["stg", "reads_c", "reads_x"]
    );
}

/// The volatile columns of `sql` over `up(x, y)`, with `declared` declared volatile.
fn volatile_declaring(sql: &str, declared: &[&str]) -> Vec<String> {
    let catalog = cat(&[("up", &["x", "y"])]);
    let reading =
        Reading::new(Folding::AsWritten).with_volatile_functions(declared.iter().copied());
    let l = analyze_with(sql, &known(&["up"]), &catalog, reading).unwrap();
    l.columns
        .iter()
        .filter(|c| c.volatile)
        .map(|c| c.name.clone())
        .collect()
}

#[test]
fn a_declared_function_is_volatile_where_its_value_goes() {
    let sql = "with s as (select x, analytics.draw(y) as d from up) select x, d, d + 1 as e from s";
    // Undeclared, a function of the project's own reads as deterministic.
    assert!(volatile_declaring(sql, &[]).is_empty());
    assert_eq!(volatile_declaring(sql, &["analytics.draw"]), ["d", "e"]);
    // What decides the rows: every column.
    let filtered = "select x, y from up where draw(x) > 0";
    assert_eq!(volatile_declaring(filtered, &["draw"]), ["x", "y"]);
    // A function of another name stays deterministic.
    assert!(volatile_declaring("select drawn(x) as d from up", &["draw"]).is_empty());
}

#[test]
fn a_declared_function_matches_by_its_last_name_in_any_case() {
    for (sql, declared) in [
        (
            "select ANALYTICS.DRAW(x) as v from up",
            r#""analytics"."Draw""#,
        ),
        ("select other_schema.draw(x) as v from up", "analytics.draw"),
        ("select draw(x) as v from up", "  Draw "),
        (r#"select "my.fn"(x) as v from up"#, r#""my.fn""#),
        ("select draw(x) as v from up", "db.analytics.draw"),
    ] {
        assert_eq!(
            volatile_declaring(sql, &[declared]),
            ["v"],
            "{sql} declaring {declared}"
        );
    }
    // An empty name matches nothing.
    assert!(volatile_declaring("select draw(x) as v from up", &["", "  "]).is_empty());
}

#[test]
fn a_volatile_function_read_as_a_table_draws_its_rows_again() {
    let sql = "select r.v from draw_rows(3) as r";
    assert_eq!(volatile_declaring(sql, &["draw_rows"]), ["v"]);
    // A table function that is not volatile returns the same rows.
    assert!(volatile_declaring(sql, &[]).is_empty());
    assert!(
        volatile_declaring("select g from generate_series(1, 3) as g", &["draw_rows"]).is_empty()
    );
    // Read as a table, a function volatile only at some argument count is so there too:
    // one-argument `age` measures from today, two-argument `age` between its arguments.
    let age_today = "select a.v from age(timestamp '2000-01-01') as a(v)";
    assert_eq!(volatile_declaring(age_today, &[]), ["v"]);
    let age_between = "select a.v from age(timestamp '2001-01-01', timestamp '2000-01-01') as a(v)";
    assert!(volatile_declaring(age_between, &[]).is_empty());
}

#[test]
fn a_build_declaring_a_function_rebuilds_what_reads_its_column() {
    let models = pairs(&[
        ("stg", "select x, analytics.draw(y) as c from up"),
        ("reads_x", "select x from stg"),
        ("reads_c", "select c from stg"),
    ]);
    let sources = cat(&[("up", &["x", "y"])]);
    let build = |reading: Reading| {
        build_project_taking(&models, &sources, None, reading, |_, _| {}).unwrap()
    };
    // `stg` is proven to change `x` alone.
    let changed = BTreeMap::from([("stg".to_string(), BTreeSet::from(["x".to_string()]))]);
    let undeclared = build(Reading::new(Folding::AsWritten)).project;
    assert_eq!(
        plan_backfill(&undeclared, &changed).models,
        ["stg", "reads_x"]
    );
    let declared =
        build(Reading::new(Folding::Lower).with_volatile_functions(["analytics.draw"])).project;
    assert_eq!(
        plan_backfill(&declared, &changed).models,
        ["stg", "reads_c", "reads_x"]
    );
}

/// A table named with a schema other than the models' is no model, whatever its last
/// name, once the project says which schema its models are in. Unqualified names, the
/// models' own schema in any case, and a project that declares none read as before.
#[test]
fn a_table_in_another_schema_is_no_model_once_the_models_schema_is_declared() {
    let models = pairs(&[
        ("stg_orders", "select id, amount_cents from raw_orders"),
        (
            "report",
            "select id, amount_cents from elsewhere.stg_orders",
        ),
        ("own", "select id, amount_cents from Analytics.stg_orders"),
        ("bare", "select id from stg_orders"),
        ("far", "select id from db.elsewhere.stg_orders"),
        ("near", "select id from db.analytics.stg_orders"),
    ]);
    let sources = cat(&[("raw_orders", &["id", "amount_cents"])]);
    let build = |reading: Reading| {
        build_project_taking(
            &models,
            &sources,
            Some(Undeclared::External),
            reading,
            |_, _| {},
        )
        .unwrap()
    };
    let deps = |built: &Built, name: &str| built.project.get(name).unwrap().depends_on.clone();
    let none = build(Reading::new(Folding::Lower));
    for name in ["report", "own", "bare", "far", "near"] {
        assert_eq!(deps(&none, name), ["stg_orders"], "{name}");
    }
    let built = build(Reading::new(Folding::Lower).with_schema("analytics"));
    for name in ["own", "bare", "near"] {
        assert_eq!(deps(&built, name), ["stg_orders"], "{name}");
    }
    for name in ["report", "far"] {
        assert!(deps(&built, name).is_empty(), "{name}");
    }
    // Its columns read the table as written, not the model.
    let amount = &built.project.get("report").unwrap().columns[1];
    assert!(
        amount.upstream.iter().all(|r| r.model != "stg_orders"),
        "{:?}",
        amount.upstream
    );
    // Read but declared nowhere, each is reported, with the model its last name is.
    let tables: Vec<(&str, &str)> = built
        .undeclared
        .iter()
        .map(|u| (u.model.as_str(), u.table.as_str()))
        .collect();
    assert_eq!(
        tables,
        [
            ("report", "elsewhere.stg_orders"),
            ("far", "db.elsewhere.stg_orders")
        ]
    );
    assert_eq!(built.undeclared[0].candidates, ["stg_orders"]);
    let plan = plan_backfill(
        &built.project,
        &BTreeMap::from([(
            "stg_orders".to_string(),
            BTreeSet::from(["amount_cents".to_string()]),
        )]),
    );
    // `report` reads another table; `bare` and `near` read only `id`.
    assert_eq!(plan.models, ["stg_orders", "own"]);
    // An empty name declares nothing.
    let empty = build(Reading::new(Folding::Lower).with_schema(" "));
    assert_eq!(deps(&empty, "report"), ["stg_orders"]);
}

/// A table in another schema can be declared as a source under its schema, with its
/// columns, as `elsewhere.stg_orders`; any case of it matches.
#[test]
fn a_source_declared_under_its_schema_is_the_table_in_another_schema() {
    let models = pairs(&[
        ("stg_orders", "select id, amount_cents from raw_orders"),
        ("report", "select * from ELSEWHERE.stg_orders"),
    ]);
    let sources = cat(&[
        ("raw_orders", &["id", "amount_cents"]),
        ("elsewhere.stg_orders", &["id", "total"]),
    ]);
    let reading = Reading::new(Folding::Lower).with_schema("analytics");
    let built = build_project_taking(
        &models,
        &sources,
        Some(Undeclared::Refuse),
        reading.clone(),
        |_, _| {},
    )
    .unwrap();
    let report = built.project.get("report").unwrap();
    assert!(report.depends_on.is_empty());
    let names: Vec<&str> = report.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "total"]);
    assert_eq!(report.columns[1].upstream[0].model, "elsewhere.stg_orders");
    // The daemon's check of some models answers as the build's.
    let checked = [("report", "select id from elsewhere.stg_orders")];
    let names = known(&["stg_orders", "report"]);
    assert!(undeclared_in(&checked, &names, &sources, &reading)
        .unwrap()
        .is_empty());
    let other = [("report", "select id from other.stg_orders")];
    let found = undeclared_in(&other, &names, &sources, &reading).unwrap();
    assert_eq!(found[0].table, "other.stg_orders");
    // A folding alone declares no schema: the model, as before.
    assert!(undeclared_in(&other, &names, &sources, Folding::Lower)
        .unwrap()
        .is_empty());
}
