//! Zero-dependency recursive-descent SQL & Eval String Parser for `Expression`.
//!
//! Supports:
//! - Full relational SQL:
//!   - `SELECT [DISTINCT] <projections> [FROM <table>[@<branch>] [FOR VERSION|TIMESTAMP AS OF <n>]]`
//!     `[WHERE <pred>] [GROUP BY <keys>] [HAVING <pred>] [ORDER BY <cols>] [LIMIT <n>] [OFFSET <m>]`
//!   - `CREATE [MATERIALIZED] VIEW <name> AS SELECT ...`
//!   - `FILTER <predicate>`
//! - Eval & Filter expressions:
//!   - SQL & C-style operators (`=`, `==`, `!=`, `<>`, `<`, `<=`, `>`, `>=`, `AND`, `&&`, `OR`, `||`, `NOT`, `!`)
//!   - Arithmetic (`+`, `-`, `*`, `/`, `%`)
//!   - `IS [NOT] NULL`, `IS [NOT] TRUE`, `IS [NOT] FALSE`
//!   - `[NOT] IN (a, b, c)`, `[NOT] BETWEEN lo AND hi`, `[NOT] LIKE` / `[NOT] ILIKE`
//!   - `CAST(expr AS TYPE)`, `CASE [op] WHEN ... THEN ... ELSE ... END`
//!   - Scalar & aggregate function calls (`COUNT(*)`, `COUNT(DISTINCT col)`, `SUM(x)`, `LOWER(s)`, ...)
//!   - Semi-structured Variant dot-paths (`variant_meta.layer`, `variant_meta.tags`).

use crate::error::{Error, Result};
use crate::expr::ast::{
    BinaryOp, Expression, FilterExpr, JoinExpr, JoinKind, LiteralValue, MergeIntoExpr,
    MergeMatchedAction, MergeNotMatchedAction, MergeSource, MergeWhenMatched,
    MergeWhenNotMatched, SelectExpr, SortOrder, UnaryOp, ViewExpr, WriteIntoExpr,
    extract_merge_equi_join_keys,
};
use crate::table::{ByKeepStrategy, BySelector, WriteMode};

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    QuotedIdent(String),
    Str(String),
    Int(i64),
    Float(f64),
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    At,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndAnd,
    PipePipe,
    Bang,
    DoubleColon,
    ColonEq,
    Colon,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Question,
    Dollar,
}

#[derive(Debug, Clone)]
struct SpannedToken {
    tok: Token,
    start: usize,
    end: usize,
}

fn tokenize(input: &str) -> Result<Vec<SpannedToken>> {
    let indexed: Vec<(usize, char)> = input.char_indices().collect();
    let n = indexed.len();
    let mut i = 0usize;
    let mut out = Vec::new();
    let byte_at = |idx: usize| -> usize {
        if idx < n {
            indexed[idx].0
        } else {
            input.len()
        }
    };

    while i < n {
        let c = indexed[i].1;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // SQL `--` line comment
        if c == '-' && i + 1 < n && indexed[i + 1].1 == '-' {
            while i < n && indexed[i].1 != '\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if c == '/' && i + 1 < n && indexed[i + 1].1 == '*' {
            i += 2;
            while i + 1 < n && !(indexed[i].1 == '*' && indexed[i + 1].1 == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }

        let tok_start = byte_at(i);
        let push_tok = |vec: &mut Vec<SpannedToken>, tok: Token, end_idx: usize| {
            vec.push(SpannedToken {
                tok,
                start: tok_start,
                end: byte_at(end_idx),
            });
        };

        match c {
            '(' => {
                i += 1;
                push_tok(&mut out, Token::LParen, i);
            }
            ')' => {
                i += 1;
                push_tok(&mut out, Token::RParen, i);
            }
            '[' => {
                i += 1;
                push_tok(&mut out, Token::LBracket, i);
            }
            ']' => {
                i += 1;
                push_tok(&mut out, Token::RBracket, i);
            }
            '{' => {
                i += 1;
                push_tok(&mut out, Token::LBrace, i);
            }
            '}' => {
                i += 1;
                push_tok(&mut out, Token::RBrace, i);
            }
            '?' => {
                i += 1;
                push_tok(&mut out, Token::Question, i);
            }
            '$' => {
                i += 1;
                push_tok(&mut out, Token::Dollar, i);
            }
            ':' => {
                if i + 1 < n && indexed[i + 1].1 == ':' {
                    i += 2;
                    push_tok(&mut out, Token::DoubleColon, i);
                } else if i + 1 < n && indexed[i + 1].1 == '=' {
                    i += 2;
                    push_tok(&mut out, Token::ColonEq, i);
                } else {
                    i += 1;
                    push_tok(&mut out, Token::Colon, i);
                }
            }
            ',' => {
                i += 1;
                push_tok(&mut out, Token::Comma, i);
            }
            ';' => {
                i += 1;
                push_tok(&mut out, Token::Semicolon, i);
            }
            '.' => {
                i += 1;
                push_tok(&mut out, Token::Dot, i);
            }
            '@' => {
                i += 1;
                push_tok(&mut out, Token::At, i);
            }
            '*' => {
                i += 1;
                push_tok(&mut out, Token::Star, i);
            }
            '+' => {
                i += 1;
                push_tok(&mut out, Token::Plus, i);
            }
            '-' => {
                i += 1;
                push_tok(&mut out, Token::Minus, i);
            }
            '/' => {
                i += 1;
                push_tok(&mut out, Token::Slash, i);
            }
            '%' => {
                i += 1;
                push_tok(&mut out, Token::Percent, i);
            }
            '=' => {
                if i + 1 < n && indexed[i + 1].1 == '=' {
                    i += 2;
                } else {
                    i += 1;
                }
                push_tok(&mut out, Token::Eq, i);
            }
            '!' => {
                if i + 1 < n && indexed[i + 1].1 == '=' {
                    i += 2;
                    push_tok(&mut out, Token::NotEq, i);
                } else {
                    i += 1;
                    push_tok(&mut out, Token::Bang, i);
                }
            }
            '<' => {
                if i + 1 < n && indexed[i + 1].1 == '=' {
                    i += 2;
                    push_tok(&mut out, Token::LtEq, i);
                } else if i + 1 < n && indexed[i + 1].1 == '>' {
                    i += 2;
                    push_tok(&mut out, Token::NotEq, i);
                } else {
                    i += 1;
                    push_tok(&mut out, Token::Lt, i);
                }
            }
            '>' => {
                if i + 1 < n && indexed[i + 1].1 == '=' {
                    i += 2;
                    push_tok(&mut out, Token::GtEq, i);
                } else {
                    i += 1;
                    push_tok(&mut out, Token::Gt, i);
                }
            }
            '&' if i + 1 < n && indexed[i + 1].1 == '&' => {
                i += 2;
                push_tok(&mut out, Token::AndAnd, i);
            }
            '|' if i + 1 < n && indexed[i + 1].1 == '|' => {
                i += 2;
                push_tok(&mut out, Token::PipePipe, i);
            }
            '\'' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < n {
                    if indexed[i].1 == '\'' {
                        if i + 1 < n && indexed[i + 1].1 == '\'' {
                            s.push('\'');
                            i += 2;
                        } else {
                            closed = true;
                            i += 1;
                            break;
                        }
                    } else if indexed[i].1 == '\\' && i + 1 < n {
                        let esc = match indexed[i + 1].1 {
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            '\'' => '\'',
                            '\\' => '\\',
                            other => other,
                        };
                        s.push(esc);
                        i += 2;
                    } else {
                        s.push(indexed[i].1);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(Error::Config(
                        "unterminated single-quoted string in expression".to_string(),
                    ));
                }
                push_tok(&mut out, Token::Str(s), i);
            }
            '"' | '`' => {
                let quote = c;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < n {
                    if indexed[i].1 == quote {
                        if i + 1 < n && indexed[i + 1].1 == quote {
                            s.push(quote);
                            i += 2;
                        } else {
                            closed = true;
                            i += 1;
                            break;
                        }
                    } else {
                        s.push(indexed[i].1);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(Error::Config(format!(
                        "unterminated {quote}-quoted identifier in expression"
                    )));
                }
                push_tok(&mut out, Token::QuotedIdent(s), i);
            }
            d if d.is_ascii_digit() => {
                let start = i;
                let mut is_float = false;
                while i < n && (indexed[i].1.is_ascii_digit() || indexed[i].1 == '_') {
                    i += 1;
                }
                if i < n && indexed[i].1 == '.' && (i + 1 >= n || indexed[i + 1].1 != '.') {
                    is_float = true;
                    i += 1;
                    while i < n && (indexed[i].1.is_ascii_digit() || indexed[i].1 == '_') {
                        i += 1;
                    }
                }
                if i < n && matches!(indexed[i].1, 'e' | 'E') {
                    is_float = true;
                    i += 1;
                    if i < n && matches!(indexed[i].1, '+' | '-') {
                        i += 1;
                    }
                    while i < n && indexed[i].1.is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_str: String = indexed[start..i]
                    .iter()
                    .map(|&(_, ch)| ch)
                    .filter(|ch| *ch != '_')
                    .collect();
                if is_float {
                    let v = num_str.parse::<f64>().map_err(|e| {
                        Error::Config(format!("invalid float literal '{num_str}': {e}"))
                    })?;
                    push_tok(&mut out, Token::Float(v), i);
                } else if let Ok(v) = num_str.parse::<i64>() {
                    push_tok(&mut out, Token::Int(v), i);
                } else {
                    let v = num_str.parse::<f64>().map_err(|e| {
                        Error::Config(format!("invalid numeric literal '{num_str}': {e}"))
                    })?;
                    push_tok(&mut out, Token::Float(v), i);
                }
            }
            ch if ch.is_alphabetic() || ch == '_' => {
                let start = i;
                while i < n && (indexed[i].1.is_alphanumeric() || indexed[i].1 == '_') {
                    i += 1;
                }
                let ident: String = indexed[start..i].iter().map(|&(_, ch)| ch).collect();
                push_tok(&mut out, Token::Ident(ident), i);
            }
            other => {
                return Err(Error::Config(format!(
                    "unexpected character '{other}' at offset {tok_start} in expression '{input}'"
                )));
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    raw_input: &'a str,
    tokens: Vec<SpannedToken>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(raw_input: &'a str, tokens: Vec<SpannedToken>) -> Self {
        Self {
            raw_input,
            tokens,
            pos: 0,
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos).map(|st| &st.tok)
    }

    fn peek_nth(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset).map(|st| &st.tok)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).map(|st| st.tok.clone());
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn current_byte_start(&self) -> usize {
        self.tokens
            .get(self.pos)
            .map(|st| st.start)
            .unwrap_or(self.raw_input.len())
    }

    fn prev_byte_end(&self) -> usize {
        if self.pos == 0 {
            0
        } else {
            self.tokens
                .get(self.pos - 1)
                .map(|st| st.end)
                .unwrap_or(self.raw_input.len())
        }
    }

    fn peek_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn peek_nth_kw(&self, offset: usize, kw: &str) -> bool {
        matches!(self.peek_nth(offset), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.peek_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(Error::Config(format!(
                "expected keyword '{kw}', found {:?}",
                self.peek()
            )))
        }
    }

    fn eat_token(&mut self, want: &Token) -> bool {
        if self.peek() == Some(want) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_token(&mut self, want: &Token) -> Result<()> {
        if self.eat_token(want) {
            Ok(())
        } else {
            Err(Error::Config(format!(
                "expected token {want:?}, found {:?}",
                self.peek()
            )))
        }
    }

    fn expect_ident_str(&mut self) -> Result<String> {
        match self.next() {
            Some(Token::Ident(s) | Token::QuotedIdent(s) | Token::Str(s)) => Ok(s),
            other => Err(Error::Config(format!(
                "expected identifier, found {other:?}"
            ))),
        }
    }

    fn parse_top_level(&mut self) -> Result<Expression> {
        let expr = if self.peek_kw("CREATE") {
            self.parse_create_statement()?
        } else if self.peek_kw("WRITE") {
            self.parse_write_into()?
        } else if self.peek_kw("INSERT") {
            self.parse_insert_into()?
        } else if self.peek_kw("COPY") {
            self.parse_copy_to()?
        } else if self.peek_kw("MERGE") {
            self.parse_merge_into()?
        } else if self.peek_kw("SELECT") {
            self.parse_select()?
        } else if self.eat_kw("FILTER") || self.eat_kw("WHERE") {
            let pred = self.parse_expr()?;
            Expression::Filter(Box::new(FilterExpr {
                input: None,
                predicate: Box::new(pred),
            }))
        } else {
            self.parse_expr()?
        };

        while self.eat_token(&Token::Semicolon) {}
        if let Some(rem) = self.peek() {
            return Err(Error::Config(format!(
                "unexpected trailing token {rem:?} in expression"
            )));
        }
        Ok(expr)
    }

    /// Parses either `CREATE [OR REPLACE] [MATERIALIZED] VIEW ...` OR
    /// `CREATE [OR REPLACE] TABLE [IF NOT EXISTS] '<target_uri>' [BY (...)] AS <SELECT ...>`.
    fn parse_create_statement(&mut self) -> Result<Expression> {
        self.expect_kw("CREATE")?;
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        if self.peek_kw("MATERIALIZED") || self.peek_kw("VIEW") {
            let materialized = self.eat_kw("MATERIALIZED");
            self.expect_kw("VIEW")?;
            let _ = (self.eat_kw("IF"), self.eat_kw("NOT"), self.eat_kw("EXISTS"));
            let name = self.expect_ident_str()?;
            self.expect_kw("AS")?;
            let query = self.parse_select()?;
            return Ok(Expression::View(Box::new(ViewExpr {
                name,
                query: Box::new(query),
                materialized,
            })));
        }

        self.expect_kw("TABLE")?;
        let _if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let target_uri = self.expect_ident_str()?;
        let by = self.try_parse_by_clause()?;
        self.expect_kw("AS")?;
        let (query, raw_query_sql) = self.parse_trailing_dml_query()?;
        let mode = if or_replace {
            WriteMode::Overwrite
        } else {
            WriteMode::ErrorIfExists
        };
        Ok(Expression::WriteInto(Box::new(WriteIntoExpr {
            target_uri,
            mode,
            by,
            query: Box::new(query),
            raw_query_sql: Some(raw_query_sql),
        })))
    }

    /// Parses `WRITE [OR REPLACE] INTO '<target_uri>' [MODE <mode>] [BY (<cols...>)] [ORDER BY <col> [FIRST|LAST]] [AS] <SELECT ...>`.
    fn parse_write_into(&mut self) -> Result<Expression> {
        self.expect_kw("WRITE")?;
        let or_replace = if self.eat_kw("OR") {
            self.expect_kw("REPLACE")?;
            true
        } else {
            false
        };
        self.expect_kw("INTO")?;
        let target_uri = self.expect_ident_str()?;

        let mut mode = if or_replace {
            WriteMode::Overwrite
        } else {
            WriteMode::Append
        };
        if self.eat_kw("MODE") {
            mode = self.parse_write_mode_clause()?;
        }

        let mut by = self.try_parse_by_clause()?;
        if by.is_some() && mode == WriteMode::Append && !or_replace {
            // If user explicitly wrote `MODE APPEND BY (id)` -> upgrade to `AppendBy`
            // (already handled in `parse_write_mode_clause`, kept consistent here).
        }
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            let ord_col = self.expect_ident_str()?;
            let keep = if self.eat_kw("FIRST") || self.eat_kw("ASC") {
                ByKeepStrategy::First
            } else {
                let _ = self.eat_kw("LAST") || self.eat_kw("DESC");
                ByKeepStrategy::Last
            };
            if let Some(ref mut sel) = by {
                sel.order_by = Some(ord_col);
                sel.keep = keep;
            }
        }
        let _ = self.eat_kw("AS");
        let (query, raw_query_sql) = self.parse_trailing_dml_query()?;

        Ok(Expression::WriteInto(Box::new(WriteIntoExpr {
            target_uri,
            mode,
            by,
            query: Box::new(query),
            raw_query_sql: Some(raw_query_sql),
        })))
    }

    fn parse_write_mode_clause(&mut self) -> Result<WriteMode> {
        let kw = self.expect_ident_str()?;
        let upper = kw.trim().to_ascii_uppercase().replace('-', "_");
        match upper.as_str() {
            "APPEND" => {
                // Distinguish `MODE APPEND SELECT ...` (`Append`) from `MODE APPEND BY (id) SELECT ...` (`AppendBy`)!
                if self.peek_kw("BY") {
                    if self.peek_nth(1) != Some(&Token::LParen) {
                        let _ = self.eat_kw("BY");
                    }
                    Ok(WriteMode::AppendBy)
                } else {
                    Ok(WriteMode::Append)
                }
            }
            "APPEND_BY" => Ok(WriteMode::AppendBy),
            "OVERWRITE" | "REPLACE" => {
                if self.eat_kw("RANGE") {
                    Ok(WriteMode::OverwriteRange)
                } else {
                    Ok(WriteMode::Overwrite)
                }
            }
            "OVERWRITE_RANGE" => Ok(WriteMode::OverwriteRange),
            "MERGE" | "UPSERT" | "MERGE_BY" => {
                // Consume optional `BY` word ONLY if it is NOT immediately followed by `(cols...)`!
                if self.peek_kw("BY") && self.peek_nth(1) != Some(&Token::LParen) {
                    let _ = self.eat_kw("BY");
                }
                Ok(WriteMode::MergeBy)
            }
            "ERROR_IF_EXISTS" | "ERROR" => {
                if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                }
                Ok(WriteMode::ErrorIfExists)
            }
            other => Err(Error::Config(format!(
                "unknown WRITE INTO MODE '{other}' (expected APPEND, OVERWRITE, OVERWRITE_RANGE, APPEND_BY, MERGE_BY, or ERROR_IF_EXISTS)"
            ))),
        }
    }

    fn try_parse_by_clause(&mut self) -> Result<Option<BySelector>> {
        if !self.eat_kw("BY") {
            return Ok(None);
        }
        self.expect_token(&Token::LParen)?;
        let mut cols = Vec::new();
        loop {
            cols.push(self.expect_ident_str()?);
            if !self.eat_token(&Token::Comma) {
                break;
            }
        }
        self.expect_token(&Token::RParen)?;
        Ok(Some(BySelector::columns(cols)))
    }

    /// Parses `INSERT [OVERWRITE] INTO '<target_uri>' [BY (<cols...>)] <SELECT ...>`.
    fn parse_insert_into(&mut self) -> Result<Expression> {
        self.expect_kw("INSERT")?;
        let is_overwrite = self.eat_kw("OVERWRITE");
        let _ = self.eat_kw("INTO");
        let target_uri = self.expect_ident_str()?;
        let by = self.try_parse_by_clause()?;
        let mode = match (is_overwrite, by.is_some()) {
            (true, true) => WriteMode::OverwriteRange,
            (true, false) => WriteMode::Overwrite,
            (false, true) => WriteMode::AppendBy,
            (false, false) => WriteMode::Append,
        };
        let (query, raw_query_sql) = self.parse_trailing_dml_query()?;
        Ok(Expression::WriteInto(Box::new(WriteIntoExpr {
            target_uri,
            mode,
            by,
            query: Box::new(query),
            raw_query_sql: Some(raw_query_sql),
        })))
    }

    /// Parses `COPY (<SELECT ...> | '<source_uri>') TO '<target_uri>' [(FORMAT ..., ...)]`.
    fn parse_copy_to(&mut self) -> Result<Expression> {
        self.expect_kw("COPY")?;
        let (query, raw_query_sql) = if self.eat_token(&Token::LParen) {
            let (q, raw) = self.parse_parenthesized_dml_query()?;
            self.expect_token(&Token::RParen)?;
            (q, raw)
        } else {
            let src_uri = self.expect_ident_str()?;
            let sel = Expression::Select(Box::new(SelectExpr {
                distinct: false,
                projections: vec![Expression::Wildcard],
                from: Some(Box::new(Expression::TableRef {
                    name: src_uri.clone(),
                    alias: None,
                    branch: None,
                    snapshot_id: None,
                    as_of_ns: None,
                })),
                filter: None,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: 0,
            }));
            let raw = format!("SELECT * FROM '{}'", src_uri.replace('\'', "''"));
            (sel, raw)
        };

        self.expect_kw("TO")?;
        let target_uri = self.expect_ident_str()?;
        let mut mode = WriteMode::Overwrite;

        // Optional trailing DuckDB COPY options `(FORMAT PARQUET, ...)`
        if self.eat_token(&Token::LParen) {
            let mut depth = 1usize;
            while depth > 0 {
                match self.next() {
                    Some(Token::LParen) => depth += 1,
                    Some(Token::RParen) => depth -= 1,
                    Some(Token::Ident(ref s)) if s.eq_ignore_ascii_case("APPEND") => {
                        mode = WriteMode::Append;
                    }
                    None => {
                        return Err(Error::Config(
                            "unclosed options parenthesis in COPY ... TO".to_string(),
                        ));
                    }
                    _ => {}
                }
            }
        }

        Ok(Expression::WriteInto(Box::new(WriteIntoExpr {
            target_uri,
            mode,
            by: None,
            query: Box::new(query),
            raw_query_sql: Some(raw_query_sql),
        })))
    }

    /// Parses full `MERGE INTO '<target_uri>' [[AS] t] USING (<SELECT ...> | '<source_uri>') [[AS] s] ON <cond> ...`.
    fn parse_merge_into(&mut self) -> Result<Expression> {
        self.expect_kw("MERGE")?;
        self.expect_kw("INTO")?;
        let target_uri = self.expect_ident_str()?;
        let target_alias = if self.eat_kw("AS") || self.is_alias_candidate() {
            Some(self.expect_ident_str()?)
        } else {
            None
        };

        self.expect_kw("USING")?;
        let source = if self.eat_token(&Token::LParen) {
            if self.peek_kw("SELECT") || self.peek_kw("WITH") {
                let (q, raw) = self.parse_parenthesized_dml_query()?;
                self.expect_token(&Token::RParen)?;
                MergeSource::Query {
                    query: Box::new(q),
                    raw_query_sql: Some(raw),
                }
            } else {
                let src_uri = self.expect_ident_str()?;
                self.expect_token(&Token::RParen)?;
                MergeSource::Uri { uri: src_uri }
            }
        } else {
            let src_uri = self.expect_ident_str()?;
            MergeSource::Uri { uri: src_uri }
        };

        let source_alias = if self.eat_kw("AS") || self.is_alias_candidate() {
            Some(self.expect_ident_str()?)
        } else {
            None
        };

        self.expect_kw("ON")?;
        let on = self.parse_expr()?;
        let (join_keys, pure_equi_on) = extract_merge_equi_join_keys(
            &on,
            target_alias.as_deref(),
            source_alias.as_deref(),
        );

        let mut when_matched = Vec::new();
        let mut when_not_matched = Vec::new();

        while self.eat_kw("WHEN") {
            if self.eat_kw("MATCHED") {
                let predicate = if self.eat_kw("AND") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect_kw("THEN")?;
                let action = if self.eat_kw("DELETE") {
                    MergeMatchedAction::Delete
                } else {
                    self.expect_kw("UPDATE")?;
                    self.expect_kw("SET")?;
                    if self.eat_token(&Token::Star) {
                        MergeMatchedAction::UpdateAll
                    } else {
                        let mut assignments = Vec::new();
                        loop {
                            let col = self.parse_merge_target_col_name(target_alias.as_deref())?;
                            self.expect_token(&Token::Eq)?;
                            let val_expr = self.parse_expr()?;
                            assignments.push((col, val_expr));
                            if !self.eat_token(&Token::Comma) {
                                break;
                            }
                        }
                        MergeMatchedAction::UpdateSet { assignments }
                    }
                };
                when_matched.push(MergeWhenMatched { predicate, action });
            } else if self.eat_kw("NOT") {
                self.expect_kw("MATCHED")?;
                if self.eat_kw("BY") {
                    let _ = self.eat_kw("TARGET");
                }
                let predicate = if self.eat_kw("AND") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect_kw("THEN")?;
                self.expect_kw("INSERT")?;
                let action = if self.eat_token(&Token::Star) {
                    MergeNotMatchedAction::InsertAll
                } else {
                    let mut columns = Vec::new();
                    if !self.peek_kw("VALUES") && self.eat_token(&Token::LParen) {
                        loop {
                            columns.push(self.parse_merge_target_col_name(target_alias.as_deref())?);
                            if !self.eat_token(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect_token(&Token::RParen)?;
                    }
                    self.expect_kw("VALUES")?;
                    self.expect_token(&Token::LParen)?;
                    let mut values = Vec::new();
                    loop {
                        values.push(self.parse_expr()?);
                        if !self.eat_token(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect_token(&Token::RParen)?;
                    MergeNotMatchedAction::InsertValues { columns, values }
                };
                when_not_matched.push(MergeWhenNotMatched { predicate, action });
            } else {
                return Err(Error::Config(format!(
                    "expected MATCHED or NOT MATCHED after WHEN in MERGE INTO, found {:?}",
                    self.peek()
                )));
            }
        }

        // Default to standard full upsert (`WHEN MATCHED THEN UPDATE SET * WHEN NOT MATCHED THEN INSERT *`)
        // when no explicit `WHEN` clauses are written!
        if when_matched.is_empty() && when_not_matched.is_empty() {
            when_matched.push(MergeWhenMatched {
                predicate: None,
                action: MergeMatchedAction::UpdateAll,
            });
            when_not_matched.push(MergeWhenNotMatched {
                predicate: None,
                action: MergeNotMatchedAction::InsertAll,
            });
        }

        Ok(Expression::MergeInto(Box::new(MergeIntoExpr {
            target_uri,
            target_alias,
            source,
            source_alias,
            on: Box::new(on),
            join_keys,
            pure_equi_on,
            when_matched,
            when_not_matched,
        })))
    }

    fn parse_merge_target_col_name(&mut self, target_alias: Option<&str>) -> Result<String> {
        let first = self.expect_ident_str()?;
        if self.eat_token(&Token::Dot) {
            let second = self.expect_ident_str()?;
            if target_alias.is_some_and(|ta| first.eq_ignore_ascii_case(ta)) {
                Ok(second)
            } else {
                Ok(format!("{first}.{second}"))
            }
        } else {
            Ok(first)
        }
    }

    /// Parses a trailing `SELECT ...` (or `WITH ... SELECT ...` analytical DuckDB query) up to `;` / EOF.
    fn parse_trailing_dml_query(&mut self) -> Result<(Expression, String)> {
        let start_byte = self.current_byte_start();
        let saved_pos = self.pos;
        if self.peek_kw("SELECT") {
            if let Ok(sel) = self.parse_select() {
                if self.peek().is_none() || self.peek() == Some(&Token::Semicolon) {
                    let end_byte = self.prev_byte_end();
                    let raw = self.raw_input[start_byte..end_byte].trim().to_string();
                    return Ok((sel, raw));
                }
            }
            // Rewind if trailing analytical SQL (`UNION`, `WINDOW`, `QUALIFY`, `OVER (...)`, etc.) followed `SELECT`
            self.pos = saved_pos;
        }
        if self.peek_kw("SELECT") || self.peek_kw("WITH") || self.peek_kw("VALUES") {
            while let Some(tok) = self.peek() {
                if tok == &Token::Semicolon {
                    break;
                }
                self.pos += 1;
            }
            let end_byte = self.prev_byte_end();
            let raw = self.raw_input[start_byte..end_byte].trim().to_string();
            return Ok((Expression::Select(Box::default()), raw));
        }
        Err(Error::Config(format!(
            "expected SELECT or WITH query in DML statement, found {:?}",
            self.peek()
        )))
    }

    /// Parses a parenthesized `(SELECT ...)` or `(WITH ... SELECT ...)` up to the matching closing `)`
    /// (caller has already consumed the opening `(` and will consume the closing `)`).
    fn parse_parenthesized_dml_query(&mut self) -> Result<(Expression, String)> {
        let start_byte = self.current_byte_start();
        let saved_pos = self.pos;
        if self.peek_kw("SELECT") {
            if let Ok(sel) = self.parse_select() {
                if self.peek() == Some(&Token::RParen) {
                    let end_byte = self.prev_byte_end();
                    let raw = self.raw_input[start_byte..end_byte].trim().to_string();
                    return Ok((sel, raw));
                }
            }
            self.pos = saved_pos;
        }
        let mut depth = 1usize;
        while let Some(tok) = self.peek() {
            match tok {
                Token::LParen => {
                    depth += 1;
                    self.pos += 1;
                }
                Token::RParen => {
                    if depth == 1 {
                        break;
                    }
                    depth -= 1;
                    self.pos += 1;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        let end_byte = self.prev_byte_end();
        let raw = self.raw_input[start_byte..end_byte].trim().to_string();
        if raw.is_empty() {
            return Err(Error::Config(
                "empty subquery inside DML parentheses".to_string(),
            ));
        }
        Ok((Expression::Select(Box::default()), raw))
    }

    fn parse_select(&mut self) -> Result<Expression> {
        self.expect_kw("SELECT")?;
        let distinct = self.eat_kw("DISTINCT");

        let mut projections = Vec::new();
        loop {
            let item = if self.eat_token(&Token::Star) {
                Expression::Wildcard
            } else {
                let e = self.parse_expr()?;
                self.parse_optional_alias(e)?
            };
            projections.push(item);
            if !self.eat_token(&Token::Comma) {
                break;
            }
        }

        let from = if self.eat_kw("FROM") {
            Some(Box::new(self.parse_from_clause()?))
        } else {
            None
        };

        let filter = if self.eat_kw("WHERE") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.eat_token(&Token::Comma) {
                    break;
                }
            }
        }

        let having = if self.eat_kw("HAVING") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.parse_expr()?;
                let mut ascending = true;
                if self.eat_kw("DESC") {
                    ascending = false;
                } else {
                    let _ = self.eat_kw("ASC");
                }
                let mut nulls_first = false;
                if self.eat_kw("NULLS") {
                    if self.eat_kw("FIRST") {
                        nulls_first = true;
                    } else {
                        let _ = self.eat_kw("LAST");
                    }
                }
                order_by.push(SortOrder {
                    expr,
                    ascending,
                    nulls_first,
                });
                if !self.eat_token(&Token::Comma) {
                    break;
                }
            }
        }

        let mut limit = None;
        let mut offset = 0usize;
        if self.eat_kw("LIMIT") {
            limit = Some(self.expect_usize()?);
        }
        if self.eat_kw("OFFSET") {
            offset = self.expect_usize()?;
        }
        if limit.is_none() && self.eat_kw("LIMIT") {
            limit = Some(self.expect_usize()?);
        }

        Ok(Expression::Select(Box::new(SelectExpr {
            distinct,
            projections,
            from,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })))
    }

    fn parse_from_clause(&mut self) -> Result<Expression> {
        let mut left = self.parse_table_factor()?;
        loop {
            if self.eat_token(&Token::Comma) {
                let right = self.parse_table_factor()?;
                left = Expression::Join(Box::new(JoinExpr {
                    left: Box::new(left),
                    right: Box::new(right),
                    kind: JoinKind::Cross,
                    on: None,
                    using_columns: Vec::new(),
                }));
                continue;
            }
            let Some(kind) = self.try_eat_join_kind()? else {
                break;
            };
            let right = self.parse_table_factor()?;
            let mut on = None;
            let mut using_columns = Vec::new();
            if self.eat_kw("ON") {
                on = Some(Box::new(self.parse_expr()?));
            } else if self.eat_kw("USING") {
                self.expect_token(&Token::LParen)?;
                loop {
                    using_columns.push(self.expect_ident_str()?);
                    if !self.eat_token(&Token::Comma) {
                        break;
                    }
                }
                self.expect_token(&Token::RParen)?;
            }
            left = Expression::Join(Box::new(JoinExpr {
                left: Box::new(left),
                right: Box::new(right),
                kind,
                on,
                using_columns,
            }));
        }
        Ok(left)
    }

    fn try_eat_join_kind(&mut self) -> Result<Option<JoinKind>> {
        if self.eat_kw("JOIN") {
            return Ok(Some(JoinKind::Inner));
        }
        if self.eat_kw("INNER") {
            self.expect_kw("JOIN")?;
            return Ok(Some(JoinKind::Inner));
        }
        if self.eat_kw("LEFT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            return Ok(Some(JoinKind::Left));
        }
        if self.eat_kw("RIGHT") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            return Ok(Some(JoinKind::Right));
        }
        if self.eat_kw("FULL") {
            let _ = self.eat_kw("OUTER");
            self.expect_kw("JOIN")?;
            return Ok(Some(JoinKind::Full));
        }
        if self.eat_kw("CROSS") {
            self.expect_kw("JOIN")?;
            return Ok(Some(JoinKind::Cross));
        }
        if self.peek_kw("NATURAL") && (self.peek_nth_kw(1, "JOIN") || self.peek_nth_kw(2, "JOIN")) {
            let _ = self.eat_kw("NATURAL");
            return self.try_eat_join_kind();
        }
        Ok(None)
    }

    fn parse_table_factor(&mut self) -> Result<Expression> {
        if self.eat_token(&Token::LParen) {
            let sub = if self.peek_kw("SELECT") {
                self.parse_select()?
            } else {
                self.parse_from_clause()?
            };
            self.expect_token(&Token::RParen)?;
            if self.eat_kw("AS") || self.is_alias_candidate() {
                let _ = self.expect_ident_str()?;
            }
            return Ok(sub);
        }

        // Support table-valued functions like `read_table('./x.parquet')`, `yggdryl_scan('./x.xlsx#Sheet2')`, `read_parquet(...)`!
        let (mut name, was_unquoted_ident) =
            if matches!(self.peek(), Some(Token::Ident(_))) && self.peek_nth(1) == Some(&Token::LParen)
            {
                let _fn_name = self.expect_ident_str()?;
                self.expect_token(&Token::LParen)?;
                let uri_arg = self.expect_ident_str()?;
                let mut depth = 1usize;
                while depth > 0 {
                    match self.next() {
                        Some(Token::LParen) => depth += 1,
                        Some(Token::RParen) => depth -= 1,
                        None => {
                            return Err(Error::Config(
                                "unclosed table function call in FROM/JOIN".to_string(),
                            ));
                        }
                        _ => {}
                    }
                }
                (uri_arg, false)
            } else {
                match self.next() {
                    Some(Token::Ident(s)) => (s, true),
                    Some(Token::QuotedIdent(s) | Token::Str(s)) => (s, false),
                    other => {
                        return Err(Error::Config(format!(
                            "expected table identifier or URI string in FROM/JOIN, found {other:?}"
                        )));
                    }
                }
            };

        if was_unquoted_ident {
            while self.eat_token(&Token::Dot) {
                let next = self.expect_ident_str()?;
                name = format!("{name}.{next}");
            }
        }

        let mut branch = None;
        if self.eat_token(&Token::At) {
            branch = Some(self.expect_ident_str()?);
        } else if !name.starts_with("http://") && !name.starts_with("https://") {
            if let Some((base_n, b)) = name.split_once('@') {
                let b_str = b.to_string();
                let base_str = base_n.to_string();
                name = base_str;
                branch = Some(b_str);
            }
        }

        let mut snapshot_id = None;
        let mut as_of_ns = None;
        if self.eat_kw("FOR") {
            if self.eat_kw("VERSION") || self.eat_kw("SYSTEM_VERSION") {
                self.expect_kw("AS")?;
                self.expect_kw("OF")?;
                snapshot_id = Some(self.expect_i64()?);
            } else if self.eat_kw("TIMESTAMP") || self.eat_kw("SYSTEM_TIME") {
                self.expect_kw("AS")?;
                self.expect_kw("OF")?;
                as_of_ns = Some(self.expect_i64()?);
            }
        }

        let alias = if self.eat_kw("AS") || self.is_alias_candidate() {
            Some(self.expect_ident_str()?)
        } else {
            None
        };

        Ok(Expression::TableRef {
            name,
            alias,
            branch,
            snapshot_id,
            as_of_ns,
        })
    }

    fn parse_optional_alias(&mut self, expr: Expression) -> Result<Expression> {
        if self.eat_kw("AS") || self.is_alias_candidate() {
            let alias = self.expect_ident_str()?;
            Ok(Expression::Alias {
                expr: Box::new(expr),
                alias,
            })
        } else {
            Ok(expr)
        }
    }

    fn is_alias_candidate(&self) -> bool {
        match self.peek() {
            Some(Token::QuotedIdent(_)) => true,
            Some(Token::Ident(s)) => !matches!(
                s.to_ascii_uppercase().as_str(),
                "FROM"
                    | "WHERE"
                    | "GROUP"
                    | "HAVING"
                    | "ORDER"
                    | "LIMIT"
                    | "OFFSET"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "IN"
                    | "IS"
                    | "BETWEEN"
                    | "LIKE"
                    | "ILIKE"
                    | "ASC"
                    | "DESC"
                    | "NULLS"
                    | "FOR"
                    | "WHEN"
                    | "THEN"
                    | "ELSE"
                    | "END"
                    | "AS"
                    | "JOIN"
                    | "INNER"
                    | "LEFT"
                    | "RIGHT"
                    | "FULL"
                    | "OUTER"
                    | "CROSS"
                    | "NATURAL"
                    | "ON"
                    | "USING"
                    | "UNION"
                    | "INTERSECT"
                    | "EXCEPT"
                    | "WINDOW"
                    | "QUALIFY"
                    | "SET"
                    | "VALUES"
                    | "INTO"
                    | "MODE"
                    | "BY"
                    | "MATCHED"
                    | "MERGE"
                    | "UPDATE"
                    | "DELETE"
                    | "INSERT"
            ),
            _ => false,
        }
    }

    fn expect_usize(&mut self) -> Result<usize> {
        match self.next() {
            Some(Token::Int(v)) if v >= 0 => Ok(v as usize),
            other => Err(Error::Config(format!(
                "expected non-negative integer, found {other:?}"
            ))),
        }
    }

    fn expect_i64(&mut self) -> Result<i64> {
        let neg = self.eat_token(&Token::Minus);
        match self.next() {
            Some(Token::Int(v)) => Ok(if neg { -v } else { v }),
            other => Err(Error::Config(format!(
                "expected integer literal, found {other:?}"
            ))),
        }
    }

    // --- Precedence Climbing Expression Grammar ---

    fn parse_expr(&mut self) -> Result<Expression> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expression> {
        let mut left = self.parse_and()?;
        loop {
            if self.eat_kw("OR") {
                let right = self.parse_and()?;
                left = Expression::Binary {
                    left: Box::new(left),
                    op: BinaryOp::Or,
                    right: Box::new(right),
                };
            } else if self.eat_token(&Token::PipePipe) {
                // `||` acts as logical OR when connecting boolean predicates, or string Concat on strings!
                let right = self.parse_and()?;
                let op = if looks_boolean_expr(&left) && looks_boolean_expr(&right) {
                    BinaryOp::Or
                } else {
                    BinaryOp::Concat
                };
                left = Expression::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expression> {
        let mut left = self.parse_not()?;
        while self.eat_kw("AND") || self.eat_token(&Token::AndAnd) {
            let right = self.parse_not()?;
            left = Expression::Binary {
                left: Box::new(left),
                op: BinaryOp::And,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expression> {
        if self.eat_kw("NOT") || self.eat_token(&Token::Bang) {
            let inner = self.parse_not()?;
            return Ok(Expression::Unary {
                op: UnaryOp::Not,
                expr: Box::new(inner),
            });
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Expression> {
        let mut left = self.parse_additive()?;

        loop {
            // `IS [NOT] NULL | TRUE | FALSE`
            if self.eat_kw("IS") {
                let neg = self.eat_kw("NOT");
                if self.eat_kw("NULL") {
                    left = Expression::Unary {
                        op: if neg {
                            UnaryOp::IsNotNull
                        } else {
                            UnaryOp::IsNull
                        },
                        expr: Box::new(left),
                    };
                    continue;
                }
                if self.eat_kw("TRUE") {
                    left = Expression::Unary {
                        op: if neg {
                            UnaryOp::IsFalse
                        } else {
                            UnaryOp::IsTrue
                        },
                        expr: Box::new(left),
                    };
                    continue;
                }
                if self.eat_kw("FALSE") {
                    left = Expression::Unary {
                        op: if neg {
                            UnaryOp::IsTrue
                        } else {
                            UnaryOp::IsFalse
                        },
                        expr: Box::new(left),
                    };
                    continue;
                }
                return Err(Error::Config(
                    "expected NULL, TRUE, or FALSE after IS [NOT]".to_string(),
                ));
            }

            // `[NOT] IN (...)`, `[NOT] BETWEEN lo AND hi`, `[NOT] LIKE / ILIKE '...'`
            let saved_pos = self.pos;
            let negated = self.eat_kw("NOT");
            if self.eat_kw("IN") {
                self.expect_token(&Token::LParen)?;
                let mut list = Vec::new();
                if !self.eat_token(&Token::RParen) {
                    loop {
                        list.push(self.parse_expr()?);
                        if !self.eat_token(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect_token(&Token::RParen)?;
                }
                left = Expression::InList {
                    expr: Box::new(left),
                    list,
                    negated,
                };
                continue;
            }
            if self.eat_kw("BETWEEN") {
                let low = self.parse_additive()?;
                self.expect_kw("AND")?;
                let high = self.parse_additive()?;
                left = Expression::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                };
                continue;
            }
            let is_like = self.eat_kw("LIKE");
            let is_ilike = if !is_like { self.eat_kw("ILIKE") } else { false };
            if is_like || is_ilike {
                let pat = match self.next() {
                    Some(Token::Str(s)) => s,
                    other => {
                        return Err(Error::Config(format!(
                            "expected string pattern after LIKE/ILIKE, found {other:?}"
                        )));
                    }
                };
                left = Expression::Like {
                    expr: Box::new(left),
                    pattern: pat,
                    case_insensitive: is_ilike,
                    negated,
                };
                continue;
            }
            if negated {
                // Rewind if `NOT` was not followed by `IN`/`BETWEEN`/`LIKE`/`ILIKE`
                self.pos = saved_pos;
            }

            let cmp_op = match self.peek() {
                Some(Token::Eq) => Some(BinaryOp::Eq),
                Some(Token::NotEq) => Some(BinaryOp::NotEq),
                Some(Token::Lt) => Some(BinaryOp::Lt),
                Some(Token::LtEq) => Some(BinaryOp::LtEq),
                Some(Token::Gt) => Some(BinaryOp::Gt),
                Some(Token::GtEq) => Some(BinaryOp::GtEq),
                _ => None,
            };
            if let Some(op) = cmp_op {
                self.pos += 1;
                let right = self.parse_additive()?;
                left = Expression::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expression> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => Some(BinaryOp::Add),
                Some(Token::Minus) => Some(BinaryOp::Sub),
                _ => None,
            };
            if let Some(op) = op {
                self.pos += 1;
                let right = self.parse_multiplicative()?;
                left = Expression::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expression> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => Some(BinaryOp::Mul),
                Some(Token::Slash) => Some(BinaryOp::Div),
                Some(Token::Percent) => Some(BinaryOp::Mod),
                _ => None,
            };
            if let Some(op) = op {
                self.pos += 1;
                let right = self.parse_unary()?;
                left = Expression::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expression> {
        if self.eat_token(&Token::Minus) {
            let inner = self.parse_unary()?;
            if let Expression::Literal {
                value: LiteralValue::Int64(v),
            } = inner
            {
                return Ok(Expression::lit_i64(-v));
            }
            if let Expression::Literal {
                value: LiteralValue::Float64(v),
            } = inner
            {
                return Ok(Expression::lit_f64(-v));
            }
            return Ok(Expression::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(inner),
            });
        }
        if self.eat_token(&Token::Plus) {
            return self.parse_unary();
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expression> {
        let mut expr = self.parse_primary()?;
        while self.eat_token(&Token::DoubleColon) {
            let ty = self.parse_cast_type_name()?;
            expr = Expression::Cast {
                expr: Box::new(expr),
                target_type: ty,
            };
        }
        Ok(expr)
    }

    fn parse_cast_type_name(&mut self) -> Result<String> {
        let mut ty = self.expect_ident_str()?;
        if self.eat_token(&Token::LParen) {
            let mut params = Vec::new();
            while !self.eat_token(&Token::RParen) {
                match self.next() {
                    Some(Token::Int(v)) => params.push(v.to_string()),
                    Some(Token::Ident(s) | Token::Str(s)) => params.push(s),
                    Some(Token::Comma) => {}
                    None => {
                        return Err(Error::Config("unclosed CAST type parameter".to_string()));
                    }
                    other => params.push(format!("{other:?}")),
                }
            }
            ty = format!("{ty}({})", params.join(","));
        }
        Ok(ty)
    }

    fn parse_primary(&mut self) -> Result<Expression> {
        if self.eat_token(&Token::LParen) {
            let expr = if self.peek_kw("SELECT") {
                self.parse_select()?
            } else {
                self.parse_expr()?
            };
            self.expect_token(&Token::RParen)?;
            return Ok(expr);
        }

        if self.eat_kw("NULL") {
            return Ok(Expression::null());
        }
        if self.eat_kw("TRUE") {
            return Ok(Expression::lit_bool(true));
        }
        if self.eat_kw("FALSE") {
            return Ok(Expression::lit_bool(false));
        }
        if self.eat_kw("CAST") {
            self.expect_token(&Token::LParen)?;
            let inner = self.parse_expr()?;
            self.expect_kw("AS")?;
            let ty = self.parse_cast_type_name()?;
            self.expect_token(&Token::RParen)?;
            return Ok(Expression::Cast {
                expr: Box::new(inner),
                target_type: ty,
            });
        }
        if self.eat_kw("CASE") {
            let operand = if !self.peek_kw("WHEN") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            let mut when_then = Vec::new();
            while self.eat_kw("WHEN") {
                let cond = self.parse_expr()?;
                self.expect_kw("THEN")?;
                let val = self.parse_expr()?;
                when_then.push((cond, val));
            }
            if when_then.is_empty() {
                return Err(Error::Config("CASE expression requires at least one WHEN".to_string()));
            }
            let else_expr = if self.eat_kw("ELSE") {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect_kw("END")?;
            return Ok(Expression::Case {
                operand,
                when_then,
                else_expr,
            });
        }
        if self.eat_kw("TIMESTAMP_NS") {
            self.expect_token(&Token::LParen)?;
            let ns = self.expect_i64()?;
            self.expect_token(&Token::RParen)?;
            return Ok(Expression::lit_ts_ns(ns));
        }

        match self.next() {
            Some(Token::Int(v)) => Ok(Expression::lit_i64(v)),
            Some(Token::Float(v)) => Ok(Expression::lit_f64(v)),
            Some(Token::Str(s)) => Ok(Expression::lit_str(s)),
            Some(Token::Star) => Ok(Expression::Wildcard),
            Some(Token::QuotedIdent(id)) => {
                let mut full = id;
                while self.eat_token(&Token::Dot) {
                    if self.eat_token(&Token::Star) {
                        return Ok(Expression::Wildcard);
                    }
                    let sub = self.expect_ident_str()?;
                    full = format!("{full}.{sub}");
                }
                Ok(Expression::col(full))
            }
            Some(Token::Ident(id)) => {
                // Function call `NAME(...)`
                if self.eat_token(&Token::LParen) {
                    let mut distinct = false;
                    let mut args = Vec::new();
                    if !self.eat_token(&Token::RParen) {
                        distinct = self.eat_kw("DISTINCT");
                        loop {
                            if self.eat_token(&Token::Star) {
                                args.push(Expression::Wildcard);
                            } else {
                                args.push(self.parse_expr()?);
                            }
                            if !self.eat_token(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect_token(&Token::RParen)?;
                    }
                    return Ok(Expression::Function {
                        name: id.to_ascii_uppercase(),
                        args,
                        distinct,
                    });
                }

                // Column or Variant dot-path (`variant_meta.layer` or `tbl.col`)
                let mut full = id;
                while self.eat_token(&Token::Dot) {
                    if self.eat_token(&Token::Star) {
                        return Ok(Expression::Wildcard);
                    }
                    let sub = self.expect_ident_str()?;
                    full = format!("{full}.{sub}");
                }
                Ok(Expression::col(full))
            }
            other => Err(Error::Config(format!(
                "unexpected token {other:?} while parsing expression"
            ))),
        }
    }
}

fn looks_boolean_expr(expr: &Expression) -> bool {
    match expr {
        Expression::Binary { op, .. } => matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::And
                | BinaryOp::Or
        ),
        Expression::Unary { op, .. } => matches!(
            op,
            UnaryOp::Not
                | UnaryOp::IsNull
                | UnaryOp::IsNotNull
                | UnaryOp::IsTrue
                | UnaryOp::IsFalse
        ),
        Expression::Between { .. } | Expression::InList { .. } | Expression::Like { .. } => true,
        Expression::Literal {
            value: LiteralValue::Bool(_),
        } => true,
        _ => false,
    }
}

/// Parses any SQL statement (`SELECT ...`, `WRITE INTO ...`, `MERGE INTO ...`, `INSERT ...`, `COPY ...`, `CREATE ...`)
/// OR filter/eval expression string.
pub fn parse_expression(input: &str) -> Result<Expression> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("cannot parse empty expression".to_string()));
    }
    let tokens = tokenize(trimmed)?;
    let mut parser = Parser::new(trimmed, tokens);
    parser.parse_top_level()
}

/// Parses a scalar/boolean filter string directly (wrapping in `Expression`).
pub fn parse_filter_only(input: &str) -> Result<Expression> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("cannot parse empty filter expression".to_string()));
    }
    let tokens = tokenize(trimmed)?;
    let mut parser = Parser::new(trimmed, tokens);
    let _ = parser.eat_kw("WHERE");
    let expr = parser.parse_expr()?;
    while parser.eat_token(&Token::Semicolon) {}
    if let Some(rem) = parser.peek() {
        return Err(Error::Config(format!(
            "unexpected trailing token {rem:?} in filter expression"
        )));
    }
    Ok(expr)
}
