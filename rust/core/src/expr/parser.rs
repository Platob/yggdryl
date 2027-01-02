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
    BinaryOp, Expression, FilterExpr, LiteralValue, SelectExpr, SortOrder, UnaryOp, ViewExpr,
};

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
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < n {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // SQL `--` line comment
        if c == '-' && i + 1 < n && chars[i + 1] == '-' {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }

        match c {
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            ';' => {
                out.push(Token::Semicolon);
                i += 1;
            }
            '.' => {
                out.push(Token::Dot);
                i += 1;
            }
            '@' => {
                out.push(Token::At);
                i += 1;
            }
            '*' => {
                out.push(Token::Star);
                i += 1;
            }
            '+' => {
                out.push(Token::Plus);
                i += 1;
            }
            '-' => {
                out.push(Token::Minus);
                i += 1;
            }
            '/' => {
                out.push(Token::Slash);
                i += 1;
            }
            '%' => {
                out.push(Token::Percent);
                i += 1;
            }
            '=' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    i += 2;
                } else {
                    i += 1;
                }
                out.push(Token::Eq);
            }
            '!' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    out.push(Token::NotEq);
                    i += 2;
                } else {
                    out.push(Token::Bang);
                    i += 1;
                }
            }
            '<' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    out.push(Token::LtEq);
                    i += 2;
                } else if i + 1 < n && chars[i + 1] == '>' {
                    out.push(Token::NotEq);
                    i += 2;
                } else {
                    out.push(Token::Lt);
                    i += 1;
                }
            }
            '>' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    out.push(Token::GtEq);
                    i += 2;
                } else {
                    out.push(Token::Gt);
                    i += 1;
                }
            }
            '&' if i + 1 < n && chars[i + 1] == '&' => {
                out.push(Token::AndAnd);
                i += 2;
            }
            '|' if i + 1 < n && chars[i + 1] == '|' => {
                out.push(Token::PipePipe);
                i += 2;
            }
            '\'' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < n {
                    if chars[i] == '\'' {
                        if i + 1 < n && chars[i + 1] == '\'' {
                            s.push('\'');
                            i += 2;
                        } else {
                            closed = true;
                            i += 1;
                            break;
                        }
                    } else if chars[i] == '\\' && i + 1 < n {
                        let esc = match chars[i + 1] {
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
                        s.push(chars[i]);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(Error::Config("unterminated single-quoted string in expression".to_string()));
                }
                out.push(Token::Str(s));
            }
            '"' | '`' => {
                let quote = c;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < n {
                    if chars[i] == quote {
                        if i + 1 < n && chars[i + 1] == quote {
                            s.push(quote);
                            i += 2;
                        } else {
                            closed = true;
                            i += 1;
                            break;
                        }
                    } else {
                        s.push(chars[i]);
                        i += 1;
                    }
                }
                if !closed {
                    return Err(Error::Config(format!(
                        "unterminated {quote}-quoted identifier in expression"
                    )));
                }
                out.push(Token::QuotedIdent(s));
            }
            d if d.is_ascii_digit() => {
                let start = i;
                let mut is_float = false;
                while i < n && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
                if i < n && chars[i] == '.' && (i + 1 >= n || chars[i + 1] != '.') {
                    is_float = true;
                    i += 1;
                    while i < n && (chars[i].is_ascii_digit() || chars[i] == '_') {
                        i += 1;
                    }
                }
                if i < n && matches!(chars[i], 'e' | 'E') {
                    is_float = true;
                    i += 1;
                    if i < n && matches!(chars[i], '+' | '-') {
                        i += 1;
                    }
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_str: String = chars[start..i]
                    .iter()
                    .copied()
                    .filter(|ch| *ch != '_')
                    .collect();
                if is_float {
                    let v = num_str.parse::<f64>().map_err(|e| {
                        Error::Config(format!("invalid float literal '{num_str}': {e}"))
                    })?;
                    out.push(Token::Float(v));
                } else if let Ok(v) = num_str.parse::<i64>() {
                    out.push(Token::Int(v));
                } else {
                    let v = num_str.parse::<f64>().map_err(|e| {
                        Error::Config(format!("invalid numeric literal '{num_str}': {e}"))
                    })?;
                    out.push(Token::Float(v));
                }
            }
            ch if ch.is_alphabetic() || ch == '_' => {
                let start = i;
                while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                out.push(Token::Ident(ident));
            }
            other => {
                return Err(Error::Config(format!(
                    "unexpected character '{other}' at offset {i} in expression '{input}'"
                )));
            }
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn peek_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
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
            self.parse_create_view()?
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

    fn parse_create_view(&mut self) -> Result<Expression> {
        self.expect_kw("CREATE")?;
        let materialized = self.eat_kw("MATERIALIZED");
        self.expect_kw("VIEW")?;
        let _ = (self.eat_kw("IF"), self.eat_kw("NOT"), self.eat_kw("EXISTS"));
        let name = self.expect_ident_str()?;
        self.expect_kw("AS")?;
        let query = self.parse_select()?;
        Ok(Expression::View(Box::new(ViewExpr {
            name,
            query: Box::new(query),
            materialized,
        })))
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
            Some(Box::new(self.parse_table_factor()?))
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

    fn parse_table_factor(&mut self) -> Result<Expression> {
        if self.eat_token(&Token::LParen) {
            let sub = if self.peek_kw("SELECT") {
                self.parse_select()?
            } else {
                self.parse_expr()?
            };
            self.expect_token(&Token::RParen)?;
            if self.eat_kw("AS") || self.is_alias_candidate() {
                let _ = self.expect_ident_str()?;
            }
            return Ok(sub);
        }

        let mut name = self.expect_ident_str()?;
        while self.eat_token(&Token::Dot) {
            let next = self.expect_ident_str()?;
            name = format!("{name}.{next}");
        }

        let mut branch = None;
        if self.eat_token(&Token::At) {
            branch = Some(self.expect_ident_str()?);
        } else if let Some((base_n, b)) = name.split_once('@') {
            let b_str = b.to_string();
            let base_str = base_n.to_string();
            name = base_str;
            branch = Some(b_str);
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

        if self.eat_kw("AS") || self.is_alias_candidate() {
            let _ = self.expect_ident_str()?;
        }

        Ok(Expression::TableRef {
            name,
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
        self.parse_primary()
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

/// Parses any SQL statement (`SELECT ...`, `CREATE VIEW ...`) OR filter/eval expression string.
pub fn parse_expression(input: &str) -> Result<Expression> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("cannot parse empty expression".to_string()));
    }
    let tokens = tokenize(trimmed)?;
    let mut parser = Parser::new(tokens);
    parser.parse_top_level()
}

/// Parses a scalar/boolean filter string directly (wrapping in `Expression`).
pub fn parse_filter_only(input: &str) -> Result<Expression> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::Config("cannot parse empty filter expression".to_string()));
    }
    let tokens = tokenize(trimmed)?;
    let mut parser = Parser::new(tokens);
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
