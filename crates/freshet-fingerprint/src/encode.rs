//! AstV3: a parsed query, in bytes Freshet spells.
//!
//! [`encode_query`] writes a query's tree into a [`FingerprintHasher`] as a stream this
//! module defines, not as a library prints it. AstV2 hashes the tree as Rust's derived
//! `Debug` prints it, which neither Freshet nor the parser promises to keep, and from
//! `sqlparser` 0.53 that output holds every identifier's position in the SQL. This
//! encoding holds no position and changes only when this file does.
//!
//! The stream:
//! - an enum value: its variant's name in this encoding (`"BinaryOp"`), then its fields;
//! - a struct: its fields, in the order `sqlparser` 0.52 declares them. No name, since
//!   its place in the tree says what it is;
//! - a string: its UTF-8 bytes, then `0xff`, which UTF-8 never holds; a `char` the same;
//! - a list: its length in eight bytes, then each item;
//! - an `Option`: a byte, 0 for none, or 1 and then the value; a `bool`: a byte;
//! - an integer: eight bytes, little-endian; a `Box`: what it holds.
//!
//! Each piece says where it ends, and a variant's name says which fields follow it, so
//! two different trees never write the same bytes, and nothing written after a tree can
//! be read as part of it.
//!
//! The names are this encoding's, written here as text: a release of `sqlparser` that
//! renames a variant leaves them as they are, so a model keeps its fingerprint across it.
//! Each struct is destructured in full and each enum matched without a wildcard, so a
//! release that adds a field or a variant does not compile until its encoding is decided
//! here.
//!
//! Normalized as AstV2 is, and no further. A parenthesized expression is written as what
//! it holds: the tree's shape already says what the parentheses grouped. The caller folds
//! identifiers as the build does first. Everything else the tree holds is written:
//! identifier quoting, literals as written, keyword spellings the parser keeps.
//!
//! Refused ([`Unsupported`]): DML inside a query (`SetExpr::Insert`, `SetExpr::Update`),
//! which would bring in every statement, and ClickHouse's `NESTED` type, which brings in
//! column definitions. A query holding one is fingerprinted as its text instead, which
//! rebuilds it on any edit: more than needed, never less.

use std::fmt;

use freshet_state::FingerprintHasher;
use sqlparser::ast;

/// A construct the encoding refuses, by what it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsupported(pub &'static str);

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AstV3 does not encode {}", self.0)
    }
}

type Res = Result<(), Unsupported>;

/// Write `query`'s tree into `h`. On a construct the encoding refuses, part of the tree
/// has been written: the caller discards `h`.
pub(crate) fn encode_query(query: &ast::Query, h: &mut FingerprintHasher) -> Res {
    query.enc(&mut Encoder(h))
}

/// Where a tree is written.
pub(crate) struct Encoder<'a>(&'a mut FingerprintHasher);

impl Encoder<'_> {
    /// An enum value's variant, by its name in this encoding.
    fn tag(&mut self, variant: &str) -> Res {
        self.0.write_str(variant);
        Ok(())
    }
}

/// A value of the tree, written as the module docs say.
trait Enc {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res;
}

impl Enc for String {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        sink.0.write_str(self);
        Ok(())
    }
}

impl Enc for char {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        sink.0.write_str(self.encode_utf8(&mut [0; 4]));
        Ok(())
    }
}

impl Enc for bool {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        sink.0.write_u8(u8::from(*self));
        Ok(())
    }
}

impl Enc for u64 {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        sink.0.write_u64(*self);
        Ok(())
    }
}

impl Enc for u32 {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        sink.0.write_u64(u64::from(*self));
        Ok(())
    }
}

impl<T: Enc> Enc for Option<T> {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            None => {
                sink.0.write_u8(0);
                Ok(())
            }
            Some(value) => {
                sink.0.write_u8(1);
                value.enc(sink)
            }
        }
    }
}

impl<T: Enc> Enc for Vec<T> {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        sink.0.write_u64(self.len() as u64);
        self.iter().try_for_each(|item| item.enc(sink))
    }
}

impl<T: Enc> Enc for Box<T> {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        (**self).enc(sink)
    }
}

// ---- sqlparser's ast/query.rs --------------------------------------------------

impl Enc for ast::AfterMatchSkip {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::AfterMatchSkip::PastLastRow => sink.tag("PastLastRow"),
            ast::AfterMatchSkip::ToNextRow => sink.tag("ToNextRow"),
            ast::AfterMatchSkip::ToFirst(f0) => {
                sink.tag("ToFirst")?;
                f0.enc(sink)
            }
            ast::AfterMatchSkip::ToLast(f0) => {
                sink.tag("ToLast")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::ConnectBy {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::ConnectBy { condition, relationships } = self;
        condition.enc(sink)?;
        relationships.enc(sink)
    }
}

impl Enc for ast::Cte {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Cte { alias, query, from, materialized } = self;
        alias.enc(sink)?;
        query.enc(sink)?;
        from.enc(sink)?;
        materialized.enc(sink)
    }
}

impl Enc for ast::CteAsMaterialized {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::CteAsMaterialized::Materialized => sink.tag("Materialized"),
            ast::CteAsMaterialized::NotMaterialized => sink.tag("NotMaterialized"),
        }
    }
}

impl Enc for ast::Distinct {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::Distinct::Distinct => sink.tag("Distinct"),
            ast::Distinct::On(f0) => {
                sink.tag("On")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::EmptyMatchesMode {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::EmptyMatchesMode::Show => sink.tag("Show"),
            ast::EmptyMatchesMode::Omit => sink.tag("Omit"),
            ast::EmptyMatchesMode::WithUnmatched => sink.tag("WithUnmatched"),
        }
    }
}

impl Enc for ast::ExceptSelectItem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::ExceptSelectItem { first_element, additional_elements } = self;
        first_element.enc(sink)?;
        additional_elements.enc(sink)
    }
}

impl Enc for ast::ExcludeSelectItem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ExcludeSelectItem::Single(f0) => {
                sink.tag("Single")?;
                f0.enc(sink)
            }
            ast::ExcludeSelectItem::Multiple(f0) => {
                sink.tag("Multiple")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::ExprWithAlias {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::ExprWithAlias { expr, alias } = self;
        expr.enc(sink)?;
        alias.enc(sink)
    }
}

impl Enc for ast::Fetch {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Fetch { with_ties, percent, quantity } = self;
        with_ties.enc(sink)?;
        percent.enc(sink)?;
        quantity.enc(sink)
    }
}

impl Enc for ast::ForClause {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ForClause::Browse => sink.tag("Browse"),
            ast::ForClause::Json { for_json, root, include_null_values, without_array_wrapper } => {
                sink.tag("Json")?;
                for_json.enc(sink)?;
                root.enc(sink)?;
                include_null_values.enc(sink)?;
                without_array_wrapper.enc(sink)
            }
            ast::ForClause::Xml { for_xml, elements, binary_base64, root, r#type } => {
                sink.tag("Xml")?;
                for_xml.enc(sink)?;
                elements.enc(sink)?;
                binary_base64.enc(sink)?;
                root.enc(sink)?;
                r#type.enc(sink)
            }
        }
    }
}

impl Enc for ast::ForJson {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ForJson::Auto => sink.tag("Auto"),
            ast::ForJson::Path => sink.tag("Path"),
        }
    }
}

impl Enc for ast::ForXml {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ForXml::Raw(f0) => {
                sink.tag("Raw")?;
                f0.enc(sink)
            }
            ast::ForXml::Auto => sink.tag("Auto"),
            ast::ForXml::Explicit => sink.tag("Explicit"),
            ast::ForXml::Path(f0) => {
                sink.tag("Path")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::FormatClause {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::FormatClause::Identifier(f0) => {
                sink.tag("Identifier")?;
                f0.enc(sink)
            }
            ast::FormatClause::Null => sink.tag("Null"),
        }
    }
}

impl Enc for ast::GroupByExpr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::GroupByExpr::All(f0) => {
                sink.tag("All")?;
                f0.enc(sink)
            }
            ast::GroupByExpr::Expressions(f0, f1) => {
                sink.tag("Expressions")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
        }
    }
}

impl Enc for ast::GroupByWithModifier {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::GroupByWithModifier::Rollup => sink.tag("Rollup"),
            ast::GroupByWithModifier::Cube => sink.tag("Cube"),
            ast::GroupByWithModifier::Totals => sink.tag("Totals"),
        }
    }
}

impl Enc for ast::IdentWithAlias {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::IdentWithAlias { ident, alias } = self;
        ident.enc(sink)?;
        alias.enc(sink)
    }
}

impl Enc for ast::IlikeSelectItem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::IlikeSelectItem { pattern } = self;
        pattern.enc(sink)
    }
}

impl Enc for ast::Interpolate {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Interpolate { exprs } = self;
        exprs.enc(sink)
    }
}

impl Enc for ast::InterpolateExpr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::InterpolateExpr { column, expr } = self;
        column.enc(sink)?;
        expr.enc(sink)
    }
}

impl Enc for ast::Join {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Join { relation, global, join_operator } = self;
        relation.enc(sink)?;
        global.enc(sink)?;
        join_operator.enc(sink)
    }
}

impl Enc for ast::JoinConstraint {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::JoinConstraint::On(f0) => {
                sink.tag("On")?;
                f0.enc(sink)
            }
            ast::JoinConstraint::Using(f0) => {
                sink.tag("Using")?;
                f0.enc(sink)
            }
            ast::JoinConstraint::Natural => sink.tag("Natural"),
            ast::JoinConstraint::None => sink.tag("None"),
        }
    }
}

impl Enc for ast::JoinOperator {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::JoinOperator::Inner(f0) => {
                sink.tag("Inner")?;
                f0.enc(sink)
            }
            ast::JoinOperator::LeftOuter(f0) => {
                sink.tag("LeftOuter")?;
                f0.enc(sink)
            }
            ast::JoinOperator::RightOuter(f0) => {
                sink.tag("RightOuter")?;
                f0.enc(sink)
            }
            ast::JoinOperator::FullOuter(f0) => {
                sink.tag("FullOuter")?;
                f0.enc(sink)
            }
            ast::JoinOperator::CrossJoin => sink.tag("CrossJoin"),
            ast::JoinOperator::LeftSemi(f0) => {
                sink.tag("LeftSemi")?;
                f0.enc(sink)
            }
            ast::JoinOperator::RightSemi(f0) => {
                sink.tag("RightSemi")?;
                f0.enc(sink)
            }
            ast::JoinOperator::LeftAnti(f0) => {
                sink.tag("LeftAnti")?;
                f0.enc(sink)
            }
            ast::JoinOperator::RightAnti(f0) => {
                sink.tag("RightAnti")?;
                f0.enc(sink)
            }
            ast::JoinOperator::CrossApply => sink.tag("CrossApply"),
            ast::JoinOperator::OuterApply => sink.tag("OuterApply"),
            ast::JoinOperator::AsOf { match_condition, constraint } => {
                sink.tag("AsOf")?;
                match_condition.enc(sink)?;
                constraint.enc(sink)
            }
        }
    }
}

impl Enc for ast::JsonTableColumn {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::JsonTableColumn::Named(f0) => {
                sink.tag("Named")?;
                f0.enc(sink)
            }
            ast::JsonTableColumn::ForOrdinality(f0) => {
                sink.tag("ForOrdinality")?;
                f0.enc(sink)
            }
            ast::JsonTableColumn::Nested(f0) => {
                sink.tag("Nested")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::JsonTableColumnErrorHandling {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::JsonTableColumnErrorHandling::Null => sink.tag("Null"),
            ast::JsonTableColumnErrorHandling::Default(f0) => {
                sink.tag("Default")?;
                f0.enc(sink)
            }
            ast::JsonTableColumnErrorHandling::Error => sink.tag("Error"),
        }
    }
}

impl Enc for ast::JsonTableNamedColumn {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::JsonTableNamedColumn { name, r#type, path, exists, on_empty, on_error } = self;
        name.enc(sink)?;
        r#type.enc(sink)?;
        path.enc(sink)?;
        exists.enc(sink)?;
        on_empty.enc(sink)?;
        on_error.enc(sink)
    }
}

impl Enc for ast::JsonTableNestedColumn {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::JsonTableNestedColumn { path, columns } = self;
        path.enc(sink)?;
        columns.enc(sink)
    }
}

impl Enc for ast::LateralView {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::LateralView { lateral_view, lateral_view_name, lateral_col_alias, outer } = self;
        lateral_view.enc(sink)?;
        lateral_view_name.enc(sink)?;
        lateral_col_alias.enc(sink)?;
        outer.enc(sink)
    }
}

impl Enc for ast::LockClause {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::LockClause { lock_type, of, nonblock } = self;
        lock_type.enc(sink)?;
        of.enc(sink)?;
        nonblock.enc(sink)
    }
}

impl Enc for ast::LockType {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::LockType::Share => sink.tag("Share"),
            ast::LockType::Update => sink.tag("Update"),
        }
    }
}

impl Enc for ast::MatchRecognizePattern {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::MatchRecognizePattern::Symbol(f0) => {
                sink.tag("Symbol")?;
                f0.enc(sink)
            }
            ast::MatchRecognizePattern::Exclude(f0) => {
                sink.tag("Exclude")?;
                f0.enc(sink)
            }
            ast::MatchRecognizePattern::Permute(f0) => {
                sink.tag("Permute")?;
                f0.enc(sink)
            }
            ast::MatchRecognizePattern::Concat(f0) => {
                sink.tag("Concat")?;
                f0.enc(sink)
            }
            ast::MatchRecognizePattern::Group(f0) => {
                sink.tag("Group")?;
                f0.enc(sink)
            }
            ast::MatchRecognizePattern::Alternation(f0) => {
                sink.tag("Alternation")?;
                f0.enc(sink)
            }
            ast::MatchRecognizePattern::Repetition(f0, f1) => {
                sink.tag("Repetition")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
        }
    }
}

impl Enc for ast::MatchRecognizeSymbol {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::MatchRecognizeSymbol::Named(f0) => {
                sink.tag("Named")?;
                f0.enc(sink)
            }
            ast::MatchRecognizeSymbol::Start => sink.tag("Start"),
            ast::MatchRecognizeSymbol::End => sink.tag("End"),
        }
    }
}

impl Enc for ast::Measure {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Measure { expr, alias } = self;
        expr.enc(sink)?;
        alias.enc(sink)
    }
}

impl Enc for ast::NamedWindowDefinition {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::NamedWindowDefinition(f0, f1) = self;
        f0.enc(sink)?;
        f1.enc(sink)
    }
}

impl Enc for ast::NamedWindowExpr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::NamedWindowExpr::NamedWindow(f0) => {
                sink.tag("NamedWindow")?;
                f0.enc(sink)
            }
            ast::NamedWindowExpr::WindowSpec(f0) => {
                sink.tag("WindowSpec")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::NonBlock {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::NonBlock::Nowait => sink.tag("Nowait"),
            ast::NonBlock::SkipLocked => sink.tag("SkipLocked"),
        }
    }
}

impl Enc for ast::Offset {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Offset { value, rows } = self;
        value.enc(sink)?;
        rows.enc(sink)
    }
}

impl Enc for ast::OffsetRows {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::OffsetRows::None => sink.tag("None"),
            ast::OffsetRows::Row => sink.tag("Row"),
            ast::OffsetRows::Rows => sink.tag("Rows"),
        }
    }
}

impl Enc for ast::OrderBy {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::OrderBy { exprs, interpolate } = self;
        exprs.enc(sink)?;
        interpolate.enc(sink)
    }
}

impl Enc for ast::OrderByExpr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::OrderByExpr { expr, asc, nulls_first, with_fill } = self;
        expr.enc(sink)?;
        asc.enc(sink)?;
        nulls_first.enc(sink)?;
        with_fill.enc(sink)
    }
}

impl Enc for ast::PivotValueSource {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::PivotValueSource::List(f0) => {
                sink.tag("List")?;
                f0.enc(sink)
            }
            ast::PivotValueSource::Any(f0) => {
                sink.tag("Any")?;
                f0.enc(sink)
            }
            ast::PivotValueSource::Subquery(f0) => {
                sink.tag("Subquery")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::Query {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Query {
            with,
            body,
            order_by,
            limit,
            limit_by,
            offset,
            fetch,
            locks,
            for_clause,
            settings,
            format_clause,
        } = self;
        with.enc(sink)?;
        body.enc(sink)?;
        order_by.enc(sink)?;
        limit.enc(sink)?;
        limit_by.enc(sink)?;
        offset.enc(sink)?;
        fetch.enc(sink)?;
        locks.enc(sink)?;
        for_clause.enc(sink)?;
        settings.enc(sink)?;
        format_clause.enc(sink)
    }
}

impl Enc for ast::RenameSelectItem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::RenameSelectItem::Single(f0) => {
                sink.tag("Single")?;
                f0.enc(sink)
            }
            ast::RenameSelectItem::Multiple(f0) => {
                sink.tag("Multiple")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::RepetitionQuantifier {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::RepetitionQuantifier::ZeroOrMore => sink.tag("ZeroOrMore"),
            ast::RepetitionQuantifier::OneOrMore => sink.tag("OneOrMore"),
            ast::RepetitionQuantifier::AtMostOne => sink.tag("AtMostOne"),
            ast::RepetitionQuantifier::Exactly(f0) => {
                sink.tag("Exactly")?;
                f0.enc(sink)
            }
            ast::RepetitionQuantifier::AtLeast(f0) => {
                sink.tag("AtLeast")?;
                f0.enc(sink)
            }
            ast::RepetitionQuantifier::AtMost(f0) => {
                sink.tag("AtMost")?;
                f0.enc(sink)
            }
            ast::RepetitionQuantifier::Range(f0, f1) => {
                sink.tag("Range")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
        }
    }
}

impl Enc for ast::ReplaceSelectElement {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::ReplaceSelectElement { expr, column_name, as_keyword } = self;
        expr.enc(sink)?;
        column_name.enc(sink)?;
        as_keyword.enc(sink)
    }
}

impl Enc for ast::ReplaceSelectItem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::ReplaceSelectItem { items } = self;
        items.enc(sink)
    }
}

impl Enc for ast::RowsPerMatch {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::RowsPerMatch::OneRow => sink.tag("OneRow"),
            ast::RowsPerMatch::AllRows(f0) => {
                sink.tag("AllRows")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::Select {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Select {
            distinct,
            top,
            top_before_distinct,
            projection,
            into,
            from,
            lateral_views,
            prewhere,
            selection,
            group_by,
            cluster_by,
            distribute_by,
            sort_by,
            having,
            named_window,
            qualify,
            window_before_qualify,
            value_table_mode,
            connect_by,
        } = self;
        distinct.enc(sink)?;
        top.enc(sink)?;
        top_before_distinct.enc(sink)?;
        projection.enc(sink)?;
        into.enc(sink)?;
        from.enc(sink)?;
        lateral_views.enc(sink)?;
        prewhere.enc(sink)?;
        selection.enc(sink)?;
        group_by.enc(sink)?;
        cluster_by.enc(sink)?;
        distribute_by.enc(sink)?;
        sort_by.enc(sink)?;
        having.enc(sink)?;
        named_window.enc(sink)?;
        qualify.enc(sink)?;
        window_before_qualify.enc(sink)?;
        value_table_mode.enc(sink)?;
        connect_by.enc(sink)
    }
}

impl Enc for ast::SelectInto {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::SelectInto { temporary, unlogged, table, name } = self;
        temporary.enc(sink)?;
        unlogged.enc(sink)?;
        table.enc(sink)?;
        name.enc(sink)
    }
}

impl Enc for ast::SelectItem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::SelectItem::UnnamedExpr(f0) => {
                sink.tag("UnnamedExpr")?;
                f0.enc(sink)
            }
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                sink.tag("ExprWithAlias")?;
                expr.enc(sink)?;
                alias.enc(sink)
            }
            ast::SelectItem::QualifiedWildcard(f0, f1) => {
                sink.tag("QualifiedWildcard")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::SelectItem::Wildcard(f0) => {
                sink.tag("Wildcard")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::SetExpr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::SetExpr::Select(f0) => {
                sink.tag("Select")?;
                f0.enc(sink)
            }
            ast::SetExpr::Query(f0) => {
                sink.tag("Query")?;
                f0.enc(sink)
            }
            ast::SetExpr::SetOperation { op, set_quantifier, left, right } => {
                sink.tag("SetOperation")?;
                op.enc(sink)?;
                set_quantifier.enc(sink)?;
                left.enc(sink)?;
                right.enc(sink)
            }
            ast::SetExpr::Values(f0) => {
                sink.tag("Values")?;
                f0.enc(sink)
            }
            ast::SetExpr::Insert(_) => Err(Unsupported("a DML statement in a query (INSERT)")),
            ast::SetExpr::Update(_) => Err(Unsupported("a DML statement in a query (UPDATE)")),
            ast::SetExpr::Table(f0) => {
                sink.tag("Table")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::SetOperator {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::SetOperator::Union => sink.tag("Union"),
            ast::SetOperator::Except => sink.tag("Except"),
            ast::SetOperator::Intersect => sink.tag("Intersect"),
        }
    }
}

impl Enc for ast::SetQuantifier {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::SetQuantifier::All => sink.tag("All"),
            ast::SetQuantifier::Distinct => sink.tag("Distinct"),
            ast::SetQuantifier::ByName => sink.tag("ByName"),
            ast::SetQuantifier::AllByName => sink.tag("AllByName"),
            ast::SetQuantifier::DistinctByName => sink.tag("DistinctByName"),
            ast::SetQuantifier::None => sink.tag("None"),
        }
    }
}

impl Enc for ast::Setting {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Setting { key, value } = self;
        key.enc(sink)?;
        value.enc(sink)
    }
}

impl Enc for ast::SymbolDefinition {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::SymbolDefinition { symbol, definition } = self;
        symbol.enc(sink)?;
        definition.enc(sink)
    }
}

impl Enc for ast::Table {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Table { table_name, schema_name } = self;
        table_name.enc(sink)?;
        schema_name.enc(sink)
    }
}

impl Enc for ast::TableAlias {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::TableAlias { name, columns } = self;
        name.enc(sink)?;
        columns.enc(sink)
    }
}

impl Enc for ast::TableFactor {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::TableFactor::Table { name, alias, args, with_hints, version, with_ordinality, partitions } => {
                sink.tag("Table")?;
                name.enc(sink)?;
                alias.enc(sink)?;
                args.enc(sink)?;
                with_hints.enc(sink)?;
                version.enc(sink)?;
                with_ordinality.enc(sink)?;
                partitions.enc(sink)
            }
            ast::TableFactor::Derived { lateral, subquery, alias } => {
                sink.tag("Derived")?;
                lateral.enc(sink)?;
                subquery.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::TableFunction { expr, alias } => {
                sink.tag("TableFunction")?;
                expr.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::Function { lateral, name, args, alias } => {
                sink.tag("Function")?;
                lateral.enc(sink)?;
                name.enc(sink)?;
                args.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::UNNEST { alias, array_exprs, with_offset, with_offset_alias, with_ordinality } => {
                sink.tag("UNNEST")?;
                alias.enc(sink)?;
                array_exprs.enc(sink)?;
                with_offset.enc(sink)?;
                with_offset_alias.enc(sink)?;
                with_ordinality.enc(sink)
            }
            ast::TableFactor::JsonTable { json_expr, json_path, columns, alias } => {
                sink.tag("JsonTable")?;
                json_expr.enc(sink)?;
                json_path.enc(sink)?;
                columns.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::NestedJoin { table_with_joins, alias } => {
                sink.tag("NestedJoin")?;
                table_with_joins.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::Pivot {
                table,
                aggregate_functions,
                value_column,
                value_source,
                default_on_null,
                alias,
            } => {
                sink.tag("Pivot")?;
                table.enc(sink)?;
                aggregate_functions.enc(sink)?;
                value_column.enc(sink)?;
                value_source.enc(sink)?;
                default_on_null.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::Unpivot { table, value, name, columns, alias } => {
                sink.tag("Unpivot")?;
                table.enc(sink)?;
                value.enc(sink)?;
                name.enc(sink)?;
                columns.enc(sink)?;
                alias.enc(sink)
            }
            ast::TableFactor::MatchRecognize {
                table,
                partition_by,
                order_by,
                measures,
                rows_per_match,
                after_match_skip,
                pattern,
                symbols,
                alias,
            } => {
                sink.tag("MatchRecognize")?;
                table.enc(sink)?;
                partition_by.enc(sink)?;
                order_by.enc(sink)?;
                measures.enc(sink)?;
                rows_per_match.enc(sink)?;
                after_match_skip.enc(sink)?;
                pattern.enc(sink)?;
                symbols.enc(sink)?;
                alias.enc(sink)
            }
        }
    }
}

impl Enc for ast::TableFunctionArgs {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::TableFunctionArgs { args, settings } = self;
        args.enc(sink)?;
        settings.enc(sink)
    }
}

impl Enc for ast::TableVersion {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::TableVersion::ForSystemTimeAsOf(f0) => {
                sink.tag("ForSystemTimeAsOf")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::TableWithJoins {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::TableWithJoins { relation, joins } = self;
        relation.enc(sink)?;
        joins.enc(sink)
    }
}

impl Enc for ast::Top {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Top { with_ties, percent, quantity } = self;
        with_ties.enc(sink)?;
        percent.enc(sink)?;
        quantity.enc(sink)
    }
}

impl Enc for ast::TopQuantity {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::TopQuantity::Expr(f0) => {
                sink.tag("Expr")?;
                f0.enc(sink)
            }
            ast::TopQuantity::Constant(f0) => {
                sink.tag("Constant")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::ValueTableMode {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ValueTableMode::AsStruct => sink.tag("AsStruct"),
            ast::ValueTableMode::AsValue => sink.tag("AsValue"),
        }
    }
}

impl Enc for ast::Values {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Values { explicit_row, rows } = self;
        explicit_row.enc(sink)?;
        rows.enc(sink)
    }
}

impl Enc for ast::WildcardAdditionalOptions {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::WildcardAdditionalOptions { opt_ilike, opt_exclude, opt_except, opt_replace, opt_rename } = self;
        opt_ilike.enc(sink)?;
        opt_exclude.enc(sink)?;
        opt_except.enc(sink)?;
        opt_replace.enc(sink)?;
        opt_rename.enc(sink)
    }
}

impl Enc for ast::With {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::With { recursive, cte_tables } = self;
        recursive.enc(sink)?;
        cte_tables.enc(sink)
    }
}

impl Enc for ast::WithFill {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::WithFill { from, to, step } = self;
        from.enc(sink)?;
        to.enc(sink)?;
        step.enc(sink)
    }
}

// ---- sqlparser's ast/mod.rs ----------------------------------------------------

impl Enc for ast::Array {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Array { elem, named } = self;
        elem.enc(sink)?;
        named.enc(sink)
    }
}

impl Enc for ast::CastFormat {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::CastFormat::Value(f0) => {
                sink.tag("Value")?;
                f0.enc(sink)
            }
            ast::CastFormat::ValueAtTimeZone(f0, f1) => {
                sink.tag("ValueAtTimeZone")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
        }
    }
}

impl Enc for ast::CastKind {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::CastKind::Cast => sink.tag("Cast"),
            ast::CastKind::TryCast => sink.tag("TryCast"),
            ast::CastKind::SafeCast => sink.tag("SafeCast"),
            ast::CastKind::DoubleColon => sink.tag("DoubleColon"),
        }
    }
}

impl Enc for ast::CeilFloorKind {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::CeilFloorKind::DateTimeField(f0) => {
                sink.tag("DateTimeField")?;
                f0.enc(sink)
            }
            ast::CeilFloorKind::Scale(f0) => {
                sink.tag("Scale")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::DictionaryField {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::DictionaryField { key, value } = self;
        key.enc(sink)?;
        value.enc(sink)
    }
}

impl Enc for ast::DuplicateTreatment {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::DuplicateTreatment::Distinct => sink.tag("Distinct"),
            ast::DuplicateTreatment::All => sink.tag("All"),
        }
    }
}

impl Enc for ast::Expr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::Expr::Identifier(f0) => {
                sink.tag("Identifier")?;
                f0.enc(sink)
            }
            ast::Expr::CompoundIdentifier(f0) => {
                sink.tag("CompoundIdentifier")?;
                f0.enc(sink)
            }
            ast::Expr::JsonAccess { value, path } => {
                sink.tag("JsonAccess")?;
                value.enc(sink)?;
                path.enc(sink)
            }
            ast::Expr::CompositeAccess { expr, key } => {
                sink.tag("CompositeAccess")?;
                expr.enc(sink)?;
                key.enc(sink)
            }
            ast::Expr::IsFalse(f0) => {
                sink.tag("IsFalse")?;
                f0.enc(sink)
            }
            ast::Expr::IsNotFalse(f0) => {
                sink.tag("IsNotFalse")?;
                f0.enc(sink)
            }
            ast::Expr::IsTrue(f0) => {
                sink.tag("IsTrue")?;
                f0.enc(sink)
            }
            ast::Expr::IsNotTrue(f0) => {
                sink.tag("IsNotTrue")?;
                f0.enc(sink)
            }
            ast::Expr::IsNull(f0) => {
                sink.tag("IsNull")?;
                f0.enc(sink)
            }
            ast::Expr::IsNotNull(f0) => {
                sink.tag("IsNotNull")?;
                f0.enc(sink)
            }
            ast::Expr::IsUnknown(f0) => {
                sink.tag("IsUnknown")?;
                f0.enc(sink)
            }
            ast::Expr::IsNotUnknown(f0) => {
                sink.tag("IsNotUnknown")?;
                f0.enc(sink)
            }
            ast::Expr::IsDistinctFrom(f0, f1) => {
                sink.tag("IsDistinctFrom")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::Expr::IsNotDistinctFrom(f0, f1) => {
                sink.tag("IsNotDistinctFrom")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::Expr::InList { expr, list, negated } => {
                sink.tag("InList")?;
                expr.enc(sink)?;
                list.enc(sink)?;
                negated.enc(sink)
            }
            ast::Expr::InSubquery { expr, subquery, negated } => {
                sink.tag("InSubquery")?;
                expr.enc(sink)?;
                subquery.enc(sink)?;
                negated.enc(sink)
            }
            ast::Expr::InUnnest { expr, array_expr, negated } => {
                sink.tag("InUnnest")?;
                expr.enc(sink)?;
                array_expr.enc(sink)?;
                negated.enc(sink)
            }
            ast::Expr::Between { expr, negated, low, high } => {
                sink.tag("Between")?;
                expr.enc(sink)?;
                negated.enc(sink)?;
                low.enc(sink)?;
                high.enc(sink)
            }
            ast::Expr::BinaryOp { left, op, right } => {
                sink.tag("BinaryOp")?;
                left.enc(sink)?;
                op.enc(sink)?;
                right.enc(sink)
            }
            ast::Expr::Like { negated, any, expr, pattern, escape_char } => {
                sink.tag("Like")?;
                negated.enc(sink)?;
                any.enc(sink)?;
                expr.enc(sink)?;
                pattern.enc(sink)?;
                escape_char.enc(sink)
            }
            ast::Expr::ILike { negated, any, expr, pattern, escape_char } => {
                sink.tag("ILike")?;
                negated.enc(sink)?;
                any.enc(sink)?;
                expr.enc(sink)?;
                pattern.enc(sink)?;
                escape_char.enc(sink)
            }
            ast::Expr::SimilarTo { negated, expr, pattern, escape_char } => {
                sink.tag("SimilarTo")?;
                negated.enc(sink)?;
                expr.enc(sink)?;
                pattern.enc(sink)?;
                escape_char.enc(sink)
            }
            ast::Expr::RLike { negated, expr, pattern, regexp } => {
                sink.tag("RLike")?;
                negated.enc(sink)?;
                expr.enc(sink)?;
                pattern.enc(sink)?;
                regexp.enc(sink)
            }
            ast::Expr::AnyOp { left, compare_op, right, is_some } => {
                sink.tag("AnyOp")?;
                left.enc(sink)?;
                compare_op.enc(sink)?;
                right.enc(sink)?;
                is_some.enc(sink)
            }
            ast::Expr::AllOp { left, compare_op, right } => {
                sink.tag("AllOp")?;
                left.enc(sink)?;
                compare_op.enc(sink)?;
                right.enc(sink)
            }
            ast::Expr::UnaryOp { op, expr } => {
                sink.tag("UnaryOp")?;
                op.enc(sink)?;
                expr.enc(sink)
            }
            ast::Expr::Convert { is_try, expr, data_type, charset, target_before_value, styles } => {
                sink.tag("Convert")?;
                is_try.enc(sink)?;
                expr.enc(sink)?;
                data_type.enc(sink)?;
                charset.enc(sink)?;
                target_before_value.enc(sink)?;
                styles.enc(sink)
            }
            ast::Expr::Cast { kind, expr, data_type, format } => {
                sink.tag("Cast")?;
                kind.enc(sink)?;
                expr.enc(sink)?;
                data_type.enc(sink)?;
                format.enc(sink)
            }
            ast::Expr::AtTimeZone { timestamp, time_zone } => {
                sink.tag("AtTimeZone")?;
                timestamp.enc(sink)?;
                time_zone.enc(sink)
            }
            ast::Expr::Extract { field, syntax, expr } => {
                sink.tag("Extract")?;
                field.enc(sink)?;
                syntax.enc(sink)?;
                expr.enc(sink)
            }
            ast::Expr::Ceil { expr, field } => {
                sink.tag("Ceil")?;
                expr.enc(sink)?;
                field.enc(sink)
            }
            ast::Expr::Floor { expr, field } => {
                sink.tag("Floor")?;
                expr.enc(sink)?;
                field.enc(sink)
            }
            ast::Expr::Position { expr, r#in } => {
                sink.tag("Position")?;
                expr.enc(sink)?;
                r#in.enc(sink)
            }
            ast::Expr::Substring { expr, substring_from, substring_for, special } => {
                sink.tag("Substring")?;
                expr.enc(sink)?;
                substring_from.enc(sink)?;
                substring_for.enc(sink)?;
                special.enc(sink)
            }
            ast::Expr::Trim { expr, trim_where, trim_what, trim_characters } => {
                sink.tag("Trim")?;
                expr.enc(sink)?;
                trim_where.enc(sink)?;
                trim_what.enc(sink)?;
                trim_characters.enc(sink)
            }
            ast::Expr::Overlay { expr, overlay_what, overlay_from, overlay_for } => {
                sink.tag("Overlay")?;
                expr.enc(sink)?;
                overlay_what.enc(sink)?;
                overlay_from.enc(sink)?;
                overlay_for.enc(sink)
            }
            ast::Expr::Collate { expr, collation } => {
                sink.tag("Collate")?;
                expr.enc(sink)?;
                collation.enc(sink)
            }
            ast::Expr::Nested(f0) => f0.enc(sink),
            ast::Expr::Value(f0) => {
                sink.tag("Value")?;
                f0.enc(sink)
            }
            ast::Expr::IntroducedString { introducer, value } => {
                sink.tag("IntroducedString")?;
                introducer.enc(sink)?;
                value.enc(sink)
            }
            ast::Expr::TypedString { data_type, value } => {
                sink.tag("TypedString")?;
                data_type.enc(sink)?;
                value.enc(sink)
            }
            ast::Expr::MapAccess { column, keys } => {
                sink.tag("MapAccess")?;
                column.enc(sink)?;
                keys.enc(sink)
            }
            ast::Expr::Function(f0) => {
                sink.tag("Function")?;
                f0.enc(sink)
            }
            ast::Expr::Case { operand, conditions, results, else_result } => {
                sink.tag("Case")?;
                operand.enc(sink)?;
                conditions.enc(sink)?;
                results.enc(sink)?;
                else_result.enc(sink)
            }
            ast::Expr::Exists { subquery, negated } => {
                sink.tag("Exists")?;
                subquery.enc(sink)?;
                negated.enc(sink)
            }
            ast::Expr::Subquery(f0) => {
                sink.tag("Subquery")?;
                f0.enc(sink)
            }
            ast::Expr::GroupingSets(f0) => {
                sink.tag("GroupingSets")?;
                f0.enc(sink)
            }
            ast::Expr::Cube(f0) => {
                sink.tag("Cube")?;
                f0.enc(sink)
            }
            ast::Expr::Rollup(f0) => {
                sink.tag("Rollup")?;
                f0.enc(sink)
            }
            ast::Expr::Tuple(f0) => {
                sink.tag("Tuple")?;
                f0.enc(sink)
            }
            ast::Expr::Struct { values, fields } => {
                sink.tag("Struct")?;
                values.enc(sink)?;
                fields.enc(sink)
            }
            ast::Expr::Named { expr, name } => {
                sink.tag("Named")?;
                expr.enc(sink)?;
                name.enc(sink)
            }
            ast::Expr::Dictionary(f0) => {
                sink.tag("Dictionary")?;
                f0.enc(sink)
            }
            ast::Expr::Map(f0) => {
                sink.tag("Map")?;
                f0.enc(sink)
            }
            ast::Expr::Subscript { expr, subscript } => {
                sink.tag("Subscript")?;
                expr.enc(sink)?;
                subscript.enc(sink)
            }
            ast::Expr::Array(f0) => {
                sink.tag("Array")?;
                f0.enc(sink)
            }
            ast::Expr::Interval(f0) => {
                sink.tag("Interval")?;
                f0.enc(sink)
            }
            ast::Expr::MatchAgainst { columns, match_value, opt_search_modifier } => {
                sink.tag("MatchAgainst")?;
                columns.enc(sink)?;
                match_value.enc(sink)?;
                opt_search_modifier.enc(sink)
            }
            ast::Expr::Wildcard => sink.tag("Wildcard"),
            ast::Expr::QualifiedWildcard(f0) => {
                sink.tag("QualifiedWildcard")?;
                f0.enc(sink)
            }
            ast::Expr::OuterJoin(f0) => {
                sink.tag("OuterJoin")?;
                f0.enc(sink)
            }
            ast::Expr::Prior(f0) => {
                sink.tag("Prior")?;
                f0.enc(sink)
            }
            ast::Expr::Lambda(f0) => {
                sink.tag("Lambda")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::ExtractSyntax {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ExtractSyntax::From => sink.tag("From"),
            ast::ExtractSyntax::Comma => sink.tag("Comma"),
        }
    }
}

impl Enc for ast::Function {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Function { name, parameters, args, filter, null_treatment, over, within_group } = self;
        name.enc(sink)?;
        parameters.enc(sink)?;
        args.enc(sink)?;
        filter.enc(sink)?;
        null_treatment.enc(sink)?;
        over.enc(sink)?;
        within_group.enc(sink)
    }
}

impl Enc for ast::FunctionArg {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::FunctionArg::Named { name, arg, operator } => {
                sink.tag("Named")?;
                name.enc(sink)?;
                arg.enc(sink)?;
                operator.enc(sink)
            }
            ast::FunctionArg::Unnamed(f0) => {
                sink.tag("Unnamed")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::FunctionArgExpr {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::FunctionArgExpr::Expr(f0) => {
                sink.tag("Expr")?;
                f0.enc(sink)
            }
            ast::FunctionArgExpr::QualifiedWildcard(f0) => {
                sink.tag("QualifiedWildcard")?;
                f0.enc(sink)
            }
            ast::FunctionArgExpr::Wildcard => sink.tag("Wildcard"),
        }
    }
}

impl Enc for ast::FunctionArgOperator {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::FunctionArgOperator::Equals => sink.tag("Equals"),
            ast::FunctionArgOperator::RightArrow => sink.tag("RightArrow"),
            ast::FunctionArgOperator::Assignment => sink.tag("Assignment"),
        }
    }
}

impl Enc for ast::FunctionArgumentClause {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::FunctionArgumentClause::IgnoreOrRespectNulls(f0) => {
                sink.tag("IgnoreOrRespectNulls")?;
                f0.enc(sink)
            }
            ast::FunctionArgumentClause::OrderBy(f0) => {
                sink.tag("OrderBy")?;
                f0.enc(sink)
            }
            ast::FunctionArgumentClause::Limit(f0) => {
                sink.tag("Limit")?;
                f0.enc(sink)
            }
            ast::FunctionArgumentClause::OnOverflow(f0) => {
                sink.tag("OnOverflow")?;
                f0.enc(sink)
            }
            ast::FunctionArgumentClause::Having(f0) => {
                sink.tag("Having")?;
                f0.enc(sink)
            }
            ast::FunctionArgumentClause::Separator(f0) => {
                sink.tag("Separator")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::FunctionArgumentList {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::FunctionArgumentList { duplicate_treatment, args, clauses } = self;
        duplicate_treatment.enc(sink)?;
        args.enc(sink)?;
        clauses.enc(sink)
    }
}

impl Enc for ast::FunctionArguments {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::FunctionArguments::None => sink.tag("None"),
            ast::FunctionArguments::Subquery(f0) => {
                sink.tag("Subquery")?;
                f0.enc(sink)
            }
            ast::FunctionArguments::List(f0) => {
                sink.tag("List")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::HavingBound {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::HavingBound(f0, f1) = self;
        f0.enc(sink)?;
        f1.enc(sink)
    }
}

impl Enc for ast::HavingBoundKind {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::HavingBoundKind::Min => sink.tag("Min"),
            ast::HavingBoundKind::Max => sink.tag("Max"),
        }
    }
}

impl Enc for ast::Ident {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Ident { value, quote_style } = self;
        value.enc(sink)?;
        quote_style.enc(sink)
    }
}

impl Enc for ast::Interval {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Interval { value, leading_field, leading_precision, last_field, fractional_seconds_precision } = self;
        value.enc(sink)?;
        leading_field.enc(sink)?;
        leading_precision.enc(sink)?;
        last_field.enc(sink)?;
        fractional_seconds_precision.enc(sink)
    }
}

impl Enc for ast::JsonPath {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::JsonPath { path } = self;
        path.enc(sink)
    }
}

impl Enc for ast::JsonPathElem {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::JsonPathElem::Dot { key, quoted } => {
                sink.tag("Dot")?;
                key.enc(sink)?;
                quoted.enc(sink)
            }
            ast::JsonPathElem::Bracket { key } => {
                sink.tag("Bracket")?;
                key.enc(sink)
            }
        }
    }
}

impl Enc for ast::LambdaFunction {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::LambdaFunction { params, body } = self;
        params.enc(sink)?;
        body.enc(sink)
    }
}

impl Enc for ast::ListAggOnOverflow {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ListAggOnOverflow::Error => sink.tag("Error"),
            ast::ListAggOnOverflow::Truncate { filler, with_count } => {
                sink.tag("Truncate")?;
                filler.enc(sink)?;
                with_count.enc(sink)
            }
        }
    }
}

impl Enc for ast::Map {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::Map { entries } = self;
        entries.enc(sink)
    }
}

impl Enc for ast::MapAccessKey {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::MapAccessKey { key, syntax } = self;
        key.enc(sink)?;
        syntax.enc(sink)
    }
}

impl Enc for ast::MapAccessSyntax {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::MapAccessSyntax::Bracket => sink.tag("Bracket"),
            ast::MapAccessSyntax::Period => sink.tag("Period"),
        }
    }
}

impl Enc for ast::MapEntry {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::MapEntry { key, value } = self;
        key.enc(sink)?;
        value.enc(sink)
    }
}

impl Enc for ast::NullTreatment {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::NullTreatment::IgnoreNulls => sink.tag("IgnoreNulls"),
            ast::NullTreatment::RespectNulls => sink.tag("RespectNulls"),
        }
    }
}

impl Enc for ast::ObjectName {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::ObjectName(f0) = self;
        f0.enc(sink)
    }
}

impl<T: Enc> Enc for ast::OneOrManyWithParens<T> {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::OneOrManyWithParens::One(f0) => {
                sink.tag("One")?;
                f0.enc(sink)
            }
            ast::OneOrManyWithParens::Many(f0) => {
                sink.tag("Many")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::SearchModifier {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::SearchModifier::InNaturalLanguageMode => sink.tag("InNaturalLanguageMode"),
            ast::SearchModifier::InNaturalLanguageModeWithQueryExpansion => {
                sink.tag("InNaturalLanguageModeWithQueryExpansion")
            }
            ast::SearchModifier::InBooleanMode => sink.tag("InBooleanMode"),
            ast::SearchModifier::WithQueryExpansion => sink.tag("WithQueryExpansion"),
        }
    }
}

impl Enc for ast::StructField {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::StructField { field_name, field_type } = self;
        field_name.enc(sink)?;
        field_type.enc(sink)
    }
}

impl Enc for ast::Subscript {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::Subscript::Index { index } => {
                sink.tag("Index")?;
                index.enc(sink)
            }
            ast::Subscript::Slice { lower_bound, upper_bound, stride } => {
                sink.tag("Slice")?;
                lower_bound.enc(sink)?;
                upper_bound.enc(sink)?;
                stride.enc(sink)
            }
        }
    }
}

impl Enc for ast::UnionField {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::UnionField { field_name, field_type } = self;
        field_name.enc(sink)?;
        field_type.enc(sink)
    }
}

impl Enc for ast::WindowFrame {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::WindowFrame { units, start_bound, end_bound } = self;
        units.enc(sink)?;
        start_bound.enc(sink)?;
        end_bound.enc(sink)
    }
}

impl Enc for ast::WindowFrameBound {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::WindowFrameBound::CurrentRow => sink.tag("CurrentRow"),
            ast::WindowFrameBound::Preceding(f0) => {
                sink.tag("Preceding")?;
                f0.enc(sink)
            }
            ast::WindowFrameBound::Following(f0) => {
                sink.tag("Following")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::WindowFrameUnits {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::WindowFrameUnits::Rows => sink.tag("Rows"),
            ast::WindowFrameUnits::Range => sink.tag("Range"),
            ast::WindowFrameUnits::Groups => sink.tag("Groups"),
        }
    }
}

impl Enc for ast::WindowSpec {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::WindowSpec { window_name, partition_by, order_by, window_frame } = self;
        window_name.enc(sink)?;
        partition_by.enc(sink)?;
        order_by.enc(sink)?;
        window_frame.enc(sink)
    }
}

impl Enc for ast::WindowType {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::WindowType::WindowSpec(f0) => {
                sink.tag("WindowSpec")?;
                f0.enc(sink)
            }
            ast::WindowType::NamedWindow(f0) => {
                sink.tag("NamedWindow")?;
                f0.enc(sink)
            }
        }
    }
}

// ---- sqlparser's ast/data_type.rs ----------------------------------------------

impl Enc for ast::ArrayElemTypeDef {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ArrayElemTypeDef::None => sink.tag("None"),
            ast::ArrayElemTypeDef::AngleBracket(f0) => {
                sink.tag("AngleBracket")?;
                f0.enc(sink)
            }
            ast::ArrayElemTypeDef::SquareBracket(f0, f1) => {
                sink.tag("SquareBracket")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::ArrayElemTypeDef::Parenthesis(f0) => {
                sink.tag("Parenthesis")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::CharLengthUnits {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::CharLengthUnits::Characters => sink.tag("Characters"),
            ast::CharLengthUnits::Octets => sink.tag("Octets"),
        }
    }
}

impl Enc for ast::CharacterLength {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::CharacterLength::IntegerLength { length, unit } => {
                sink.tag("IntegerLength")?;
                length.enc(sink)?;
                unit.enc(sink)
            }
            ast::CharacterLength::Max => sink.tag("Max"),
        }
    }
}

impl Enc for ast::DataType {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::DataType::Character(f0) => {
                sink.tag("Character")?;
                f0.enc(sink)
            }
            ast::DataType::Char(f0) => {
                sink.tag("Char")?;
                f0.enc(sink)
            }
            ast::DataType::CharacterVarying(f0) => {
                sink.tag("CharacterVarying")?;
                f0.enc(sink)
            }
            ast::DataType::CharVarying(f0) => {
                sink.tag("CharVarying")?;
                f0.enc(sink)
            }
            ast::DataType::Varchar(f0) => {
                sink.tag("Varchar")?;
                f0.enc(sink)
            }
            ast::DataType::Nvarchar(f0) => {
                sink.tag("Nvarchar")?;
                f0.enc(sink)
            }
            ast::DataType::Uuid => sink.tag("Uuid"),
            ast::DataType::CharacterLargeObject(f0) => {
                sink.tag("CharacterLargeObject")?;
                f0.enc(sink)
            }
            ast::DataType::CharLargeObject(f0) => {
                sink.tag("CharLargeObject")?;
                f0.enc(sink)
            }
            ast::DataType::Clob(f0) => {
                sink.tag("Clob")?;
                f0.enc(sink)
            }
            ast::DataType::Binary(f0) => {
                sink.tag("Binary")?;
                f0.enc(sink)
            }
            ast::DataType::Varbinary(f0) => {
                sink.tag("Varbinary")?;
                f0.enc(sink)
            }
            ast::DataType::Blob(f0) => {
                sink.tag("Blob")?;
                f0.enc(sink)
            }
            ast::DataType::Bytes(f0) => {
                sink.tag("Bytes")?;
                f0.enc(sink)
            }
            ast::DataType::Numeric(f0) => {
                sink.tag("Numeric")?;
                f0.enc(sink)
            }
            ast::DataType::Decimal(f0) => {
                sink.tag("Decimal")?;
                f0.enc(sink)
            }
            ast::DataType::BigNumeric(f0) => {
                sink.tag("BigNumeric")?;
                f0.enc(sink)
            }
            ast::DataType::BigDecimal(f0) => {
                sink.tag("BigDecimal")?;
                f0.enc(sink)
            }
            ast::DataType::Dec(f0) => {
                sink.tag("Dec")?;
                f0.enc(sink)
            }
            ast::DataType::Float(f0) => {
                sink.tag("Float")?;
                f0.enc(sink)
            }
            ast::DataType::TinyInt(f0) => {
                sink.tag("TinyInt")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedTinyInt(f0) => {
                sink.tag("UnsignedTinyInt")?;
                f0.enc(sink)
            }
            ast::DataType::Int2(f0) => {
                sink.tag("Int2")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedInt2(f0) => {
                sink.tag("UnsignedInt2")?;
                f0.enc(sink)
            }
            ast::DataType::SmallInt(f0) => {
                sink.tag("SmallInt")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedSmallInt(f0) => {
                sink.tag("UnsignedSmallInt")?;
                f0.enc(sink)
            }
            ast::DataType::MediumInt(f0) => {
                sink.tag("MediumInt")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedMediumInt(f0) => {
                sink.tag("UnsignedMediumInt")?;
                f0.enc(sink)
            }
            ast::DataType::Int(f0) => {
                sink.tag("Int")?;
                f0.enc(sink)
            }
            ast::DataType::Int4(f0) => {
                sink.tag("Int4")?;
                f0.enc(sink)
            }
            ast::DataType::Int8(f0) => {
                sink.tag("Int8")?;
                f0.enc(sink)
            }
            ast::DataType::Int16 => sink.tag("Int16"),
            ast::DataType::Int32 => sink.tag("Int32"),
            ast::DataType::Int64 => sink.tag("Int64"),
            ast::DataType::Int128 => sink.tag("Int128"),
            ast::DataType::Int256 => sink.tag("Int256"),
            ast::DataType::Integer(f0) => {
                sink.tag("Integer")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedInt(f0) => {
                sink.tag("UnsignedInt")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedInt4(f0) => {
                sink.tag("UnsignedInt4")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedInteger(f0) => {
                sink.tag("UnsignedInteger")?;
                f0.enc(sink)
            }
            ast::DataType::UInt8 => sink.tag("UInt8"),
            ast::DataType::UInt16 => sink.tag("UInt16"),
            ast::DataType::UInt32 => sink.tag("UInt32"),
            ast::DataType::UInt64 => sink.tag("UInt64"),
            ast::DataType::UInt128 => sink.tag("UInt128"),
            ast::DataType::UInt256 => sink.tag("UInt256"),
            ast::DataType::BigInt(f0) => {
                sink.tag("BigInt")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedBigInt(f0) => {
                sink.tag("UnsignedBigInt")?;
                f0.enc(sink)
            }
            ast::DataType::UnsignedInt8(f0) => {
                sink.tag("UnsignedInt8")?;
                f0.enc(sink)
            }
            ast::DataType::Float4 => sink.tag("Float4"),
            ast::DataType::Float32 => sink.tag("Float32"),
            ast::DataType::Float64 => sink.tag("Float64"),
            ast::DataType::Real => sink.tag("Real"),
            ast::DataType::Float8 => sink.tag("Float8"),
            ast::DataType::Double => sink.tag("Double"),
            ast::DataType::DoublePrecision => sink.tag("DoublePrecision"),
            ast::DataType::Bool => sink.tag("Bool"),
            ast::DataType::Boolean => sink.tag("Boolean"),
            ast::DataType::Date => sink.tag("Date"),
            ast::DataType::Date32 => sink.tag("Date32"),
            ast::DataType::Time(f0, f1) => {
                sink.tag("Time")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::DataType::Datetime(f0) => {
                sink.tag("Datetime")?;
                f0.enc(sink)
            }
            ast::DataType::Datetime64(f0, f1) => {
                sink.tag("Datetime64")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::DataType::Timestamp(f0, f1) => {
                sink.tag("Timestamp")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::DataType::Interval => sink.tag("Interval"),
            ast::DataType::JSON => sink.tag("JSON"),
            ast::DataType::JSONB => sink.tag("JSONB"),
            ast::DataType::Regclass => sink.tag("Regclass"),
            ast::DataType::Text => sink.tag("Text"),
            ast::DataType::String(f0) => {
                sink.tag("String")?;
                f0.enc(sink)
            }
            ast::DataType::FixedString(f0) => {
                sink.tag("FixedString")?;
                f0.enc(sink)
            }
            ast::DataType::Bytea => sink.tag("Bytea"),
            ast::DataType::Custom(f0, f1) => {
                sink.tag("Custom")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::DataType::Array(f0) => {
                sink.tag("Array")?;
                f0.enc(sink)
            }
            ast::DataType::Map(f0, f1) => {
                sink.tag("Map")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::DataType::Tuple(f0) => {
                sink.tag("Tuple")?;
                f0.enc(sink)
            }
            ast::DataType::Nested(_) => Err(Unsupported("ClickHouse's NESTED type")),
            ast::DataType::Enum(f0) => {
                sink.tag("Enum")?;
                f0.enc(sink)
            }
            ast::DataType::Set(f0) => {
                sink.tag("Set")?;
                f0.enc(sink)
            }
            ast::DataType::Struct(f0, f1) => {
                sink.tag("Struct")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::DataType::Union(f0) => {
                sink.tag("Union")?;
                f0.enc(sink)
            }
            ast::DataType::Nullable(f0) => {
                sink.tag("Nullable")?;
                f0.enc(sink)
            }
            ast::DataType::LowCardinality(f0) => {
                sink.tag("LowCardinality")?;
                f0.enc(sink)
            }
            ast::DataType::Unspecified => sink.tag("Unspecified"),
            ast::DataType::Trigger => sink.tag("Trigger"),
        }
    }
}

impl Enc for ast::ExactNumberInfo {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::ExactNumberInfo::None => sink.tag("None"),
            ast::ExactNumberInfo::Precision(f0) => {
                sink.tag("Precision")?;
                f0.enc(sink)
            }
            ast::ExactNumberInfo::PrecisionAndScale(f0, f1) => {
                sink.tag("PrecisionAndScale")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
        }
    }
}

impl Enc for ast::StructBracketKind {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::StructBracketKind::Parentheses => sink.tag("Parentheses"),
            ast::StructBracketKind::AngleBrackets => sink.tag("AngleBrackets"),
        }
    }
}

impl Enc for ast::TimezoneInfo {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::TimezoneInfo::None => sink.tag("None"),
            ast::TimezoneInfo::WithTimeZone => sink.tag("WithTimeZone"),
            ast::TimezoneInfo::WithoutTimeZone => sink.tag("WithoutTimeZone"),
            ast::TimezoneInfo::Tz => sink.tag("Tz"),
        }
    }
}

// ---- sqlparser's ast/value.rs --------------------------------------------------

impl Enc for ast::DateTimeField {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::DateTimeField::Year => sink.tag("Year"),
            ast::DateTimeField::Month => sink.tag("Month"),
            ast::DateTimeField::Week(f0) => {
                sink.tag("Week")?;
                f0.enc(sink)
            }
            ast::DateTimeField::Day => sink.tag("Day"),
            ast::DateTimeField::DayOfWeek => sink.tag("DayOfWeek"),
            ast::DateTimeField::DayOfYear => sink.tag("DayOfYear"),
            ast::DateTimeField::Date => sink.tag("Date"),
            ast::DateTimeField::Datetime => sink.tag("Datetime"),
            ast::DateTimeField::Hour => sink.tag("Hour"),
            ast::DateTimeField::Minute => sink.tag("Minute"),
            ast::DateTimeField::Second => sink.tag("Second"),
            ast::DateTimeField::Century => sink.tag("Century"),
            ast::DateTimeField::Decade => sink.tag("Decade"),
            ast::DateTimeField::Dow => sink.tag("Dow"),
            ast::DateTimeField::Doy => sink.tag("Doy"),
            ast::DateTimeField::Epoch => sink.tag("Epoch"),
            ast::DateTimeField::Isodow => sink.tag("Isodow"),
            ast::DateTimeField::IsoWeek => sink.tag("IsoWeek"),
            ast::DateTimeField::Isoyear => sink.tag("Isoyear"),
            ast::DateTimeField::Julian => sink.tag("Julian"),
            ast::DateTimeField::Microsecond => sink.tag("Microsecond"),
            ast::DateTimeField::Microseconds => sink.tag("Microseconds"),
            ast::DateTimeField::Millenium => sink.tag("Millenium"),
            ast::DateTimeField::Millennium => sink.tag("Millennium"),
            ast::DateTimeField::Millisecond => sink.tag("Millisecond"),
            ast::DateTimeField::Milliseconds => sink.tag("Milliseconds"),
            ast::DateTimeField::Nanosecond => sink.tag("Nanosecond"),
            ast::DateTimeField::Nanoseconds => sink.tag("Nanoseconds"),
            ast::DateTimeField::Quarter => sink.tag("Quarter"),
            ast::DateTimeField::Time => sink.tag("Time"),
            ast::DateTimeField::Timezone => sink.tag("Timezone"),
            ast::DateTimeField::TimezoneAbbr => sink.tag("TimezoneAbbr"),
            ast::DateTimeField::TimezoneHour => sink.tag("TimezoneHour"),
            ast::DateTimeField::TimezoneMinute => sink.tag("TimezoneMinute"),
            ast::DateTimeField::TimezoneRegion => sink.tag("TimezoneRegion"),
            ast::DateTimeField::NoDateTime => sink.tag("NoDateTime"),
            ast::DateTimeField::Custom(f0) => {
                sink.tag("Custom")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::DollarQuotedString {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        let ast::DollarQuotedString { value, tag } = self;
        value.enc(sink)?;
        tag.enc(sink)
    }
}

impl Enc for ast::TrimWhereField {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::TrimWhereField::Both => sink.tag("Both"),
            ast::TrimWhereField::Leading => sink.tag("Leading"),
            ast::TrimWhereField::Trailing => sink.tag("Trailing"),
        }
    }
}

impl Enc for ast::Value {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::Value::Number(f0, f1) => {
                sink.tag("Number")?;
                f0.enc(sink)?;
                f1.enc(sink)
            }
            ast::Value::SingleQuotedString(f0) => {
                sink.tag("SingleQuotedString")?;
                f0.enc(sink)
            }
            ast::Value::DollarQuotedString(f0) => {
                sink.tag("DollarQuotedString")?;
                f0.enc(sink)
            }
            ast::Value::TripleSingleQuotedString(f0) => {
                sink.tag("TripleSingleQuotedString")?;
                f0.enc(sink)
            }
            ast::Value::TripleDoubleQuotedString(f0) => {
                sink.tag("TripleDoubleQuotedString")?;
                f0.enc(sink)
            }
            ast::Value::EscapedStringLiteral(f0) => {
                sink.tag("EscapedStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::UnicodeStringLiteral(f0) => {
                sink.tag("UnicodeStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::SingleQuotedByteStringLiteral(f0) => {
                sink.tag("SingleQuotedByteStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::DoubleQuotedByteStringLiteral(f0) => {
                sink.tag("DoubleQuotedByteStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::TripleSingleQuotedByteStringLiteral(f0) => {
                sink.tag("TripleSingleQuotedByteStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::TripleDoubleQuotedByteStringLiteral(f0) => {
                sink.tag("TripleDoubleQuotedByteStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::SingleQuotedRawStringLiteral(f0) => {
                sink.tag("SingleQuotedRawStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::DoubleQuotedRawStringLiteral(f0) => {
                sink.tag("DoubleQuotedRawStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::TripleSingleQuotedRawStringLiteral(f0) => {
                sink.tag("TripleSingleQuotedRawStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::TripleDoubleQuotedRawStringLiteral(f0) => {
                sink.tag("TripleDoubleQuotedRawStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::NationalStringLiteral(f0) => {
                sink.tag("NationalStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::HexStringLiteral(f0) => {
                sink.tag("HexStringLiteral")?;
                f0.enc(sink)
            }
            ast::Value::DoubleQuotedString(f0) => {
                sink.tag("DoubleQuotedString")?;
                f0.enc(sink)
            }
            ast::Value::Boolean(f0) => {
                sink.tag("Boolean")?;
                f0.enc(sink)
            }
            ast::Value::Null => sink.tag("Null"),
            ast::Value::Placeholder(f0) => {
                sink.tag("Placeholder")?;
                f0.enc(sink)
            }
        }
    }
}

// ---- sqlparser's ast/operator.rs -----------------------------------------------

impl Enc for ast::BinaryOperator {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::BinaryOperator::Plus => sink.tag("Plus"),
            ast::BinaryOperator::Minus => sink.tag("Minus"),
            ast::BinaryOperator::Multiply => sink.tag("Multiply"),
            ast::BinaryOperator::Divide => sink.tag("Divide"),
            ast::BinaryOperator::Modulo => sink.tag("Modulo"),
            ast::BinaryOperator::StringConcat => sink.tag("StringConcat"),
            ast::BinaryOperator::Gt => sink.tag("Gt"),
            ast::BinaryOperator::Lt => sink.tag("Lt"),
            ast::BinaryOperator::GtEq => sink.tag("GtEq"),
            ast::BinaryOperator::LtEq => sink.tag("LtEq"),
            ast::BinaryOperator::Spaceship => sink.tag("Spaceship"),
            ast::BinaryOperator::Eq => sink.tag("Eq"),
            ast::BinaryOperator::NotEq => sink.tag("NotEq"),
            ast::BinaryOperator::And => sink.tag("And"),
            ast::BinaryOperator::Or => sink.tag("Or"),
            ast::BinaryOperator::Xor => sink.tag("Xor"),
            ast::BinaryOperator::BitwiseOr => sink.tag("BitwiseOr"),
            ast::BinaryOperator::BitwiseAnd => sink.tag("BitwiseAnd"),
            ast::BinaryOperator::BitwiseXor => sink.tag("BitwiseXor"),
            ast::BinaryOperator::DuckIntegerDivide => sink.tag("DuckIntegerDivide"),
            ast::BinaryOperator::MyIntegerDivide => sink.tag("MyIntegerDivide"),
            ast::BinaryOperator::Custom(f0) => {
                sink.tag("Custom")?;
                f0.enc(sink)
            }
            ast::BinaryOperator::PGBitwiseXor => sink.tag("PGBitwiseXor"),
            ast::BinaryOperator::PGBitwiseShiftLeft => sink.tag("PGBitwiseShiftLeft"),
            ast::BinaryOperator::PGBitwiseShiftRight => sink.tag("PGBitwiseShiftRight"),
            ast::BinaryOperator::PGExp => sink.tag("PGExp"),
            ast::BinaryOperator::PGOverlap => sink.tag("PGOverlap"),
            ast::BinaryOperator::PGRegexMatch => sink.tag("PGRegexMatch"),
            ast::BinaryOperator::PGRegexIMatch => sink.tag("PGRegexIMatch"),
            ast::BinaryOperator::PGRegexNotMatch => sink.tag("PGRegexNotMatch"),
            ast::BinaryOperator::PGRegexNotIMatch => sink.tag("PGRegexNotIMatch"),
            ast::BinaryOperator::PGLikeMatch => sink.tag("PGLikeMatch"),
            ast::BinaryOperator::PGILikeMatch => sink.tag("PGILikeMatch"),
            ast::BinaryOperator::PGNotLikeMatch => sink.tag("PGNotLikeMatch"),
            ast::BinaryOperator::PGNotILikeMatch => sink.tag("PGNotILikeMatch"),
            ast::BinaryOperator::PGStartsWith => sink.tag("PGStartsWith"),
            ast::BinaryOperator::Arrow => sink.tag("Arrow"),
            ast::BinaryOperator::LongArrow => sink.tag("LongArrow"),
            ast::BinaryOperator::HashArrow => sink.tag("HashArrow"),
            ast::BinaryOperator::HashLongArrow => sink.tag("HashLongArrow"),
            ast::BinaryOperator::AtAt => sink.tag("AtAt"),
            ast::BinaryOperator::AtArrow => sink.tag("AtArrow"),
            ast::BinaryOperator::ArrowAt => sink.tag("ArrowAt"),
            ast::BinaryOperator::HashMinus => sink.tag("HashMinus"),
            ast::BinaryOperator::AtQuestion => sink.tag("AtQuestion"),
            ast::BinaryOperator::Question => sink.tag("Question"),
            ast::BinaryOperator::QuestionAnd => sink.tag("QuestionAnd"),
            ast::BinaryOperator::QuestionPipe => sink.tag("QuestionPipe"),
            ast::BinaryOperator::PGCustomBinaryOperator(f0) => {
                sink.tag("PGCustomBinaryOperator")?;
                f0.enc(sink)
            }
        }
    }
}

impl Enc for ast::UnaryOperator {
    fn enc(&self, sink: &mut Encoder<'_>) -> Res {
        match self {
            ast::UnaryOperator::Plus => sink.tag("Plus"),
            ast::UnaryOperator::Minus => sink.tag("Minus"),
            ast::UnaryOperator::Not => sink.tag("Not"),
            ast::UnaryOperator::PGBitwiseNot => sink.tag("PGBitwiseNot"),
            ast::UnaryOperator::PGSquareRoot => sink.tag("PGSquareRoot"),
            ast::UnaryOperator::PGCubeRoot => sink.tag("PGCubeRoot"),
            ast::UnaryOperator::PGPostfixFactorial => sink.tag("PGPostfixFactorial"),
            ast::UnaryOperator::PGPrefixFactorial => sink.tag("PGPrefixFactorial"),
            ast::UnaryOperator::PGAbs => sink.tag("PGAbs"),
        }
    }
}
