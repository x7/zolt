//! Turns tokens into a syntax tree.

use crate::ast::*;
use crate::diagnostics::{Diagnostic, Span};
use crate::lexer::{lex, lex_range, number_too_big, Keyword, SpannedToken, StringPart, Token};
use std::rc::Rc;

type Parsed<T> = Result<T, Diagnostic>;

pub fn parse_module(text: &str, file: u32) -> Parsed<Module> {
    let mut parser = Parser {
        text,
        tokens: lex(text, file)?,
        position: 0,
        allow_struct_literal: true,
        allow_arrow: true,
    };
    parser.module()
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<SpannedToken>,
    position: usize,
    /// Off in places like `if x {`, where a brace has to start the body.
    allow_struct_literal: bool,
    /// Off in match guards, where `=>` belongs to the arm.
    allow_arrow: bool,
}

impl<'a> Parser<'a> {
    // ----- Token helpers -----

    fn token(&self) -> &Token {
        &self.tokens[self.position].token
    }

    fn token_at(&self, ahead: usize) -> &Token {
        let index = (self.position + ahead).min(self.tokens.len() - 1);
        &self.tokens[index].token
    }

    fn span(&self) -> Span {
        self.tokens[self.position].span
    }

    fn previous_span(&self) -> Span {
        self.tokens[self.position.saturating_sub(1)].span
    }

    fn starts_line(&self) -> bool {
        self.tokens[self.position].starts_line
    }

    fn advance(&mut self) {
        if self.position + 1 < self.tokens.len() {
            self.position += 1;
        }
    }

    fn at(&self, symbol: &str) -> bool {
        matches!(self.token(), Token::Symbol(found) if *found == symbol)
    }

    fn at_ahead(&self, ahead: usize, symbol: &str) -> bool {
        matches!(self.token_at(ahead), Token::Symbol(found) if *found == symbol)
    }

    fn eat(&mut self, symbol: &str) -> bool {
        let found = self.at(symbol);
        if found {
            self.advance();
        }
        found
    }

    fn at_keyword(&self, keyword: Keyword) -> bool {
        *self.token() == Token::Keyword(keyword)
    }

    fn eat_keyword(&mut self, keyword: Keyword) -> bool {
        let found = self.at_keyword(keyword);
        if found {
            self.advance();
        }
        found
    }

    fn describe_token(&self) -> String {
        match self.token() {
            Token::Eof => "the end of the file".to_string(),
            Token::Str(_) => "a string".to_string(),
            _ => {
                let span = self.span();
                format!("`{}`", &self.text[span.start as usize..span.end as usize])
            }
        }
    }

    fn unexpected(&self, wanted: &str) -> Diagnostic {
        Diagnostic::new(
            self.span(),
            format!("expected {wanted}, found {}", self.describe_token()),
        )
    }

    fn expect(&mut self, symbol: &str) -> Parsed<Span> {
        let span = self.span();
        if self.eat(symbol) {
            Ok(span)
        } else {
            Err(self.unexpected(&format!("`{symbol}`")))
        }
    }

    fn name(&mut self, wanted: &str) -> Parsed<Name> {
        let span = self.span();
        match self.token() {
            Token::Ident(text) => {
                let text = text.clone();
                self.advance();
                Ok(Name { text, span })
            }
            Token::Keyword(keyword) => Err(Diagnostic::new(
                span,
                format!("`{}` is a keyword and can't be used as a name", keyword.text()),
            )),
            _ => Err(self.unexpected(wanted)),
        }
    }

    /// Parses comma-separated items up to a closing symbol. A trailing comma
    /// is fine.
    fn list<T>(
        &mut self,
        close: &str,
        mut item: impl FnMut(&mut Self) -> Parsed<T>,
    ) -> Parsed<Vec<T>> {
        let mut items = Vec::new();
        while !self.at(close) {
            items.push(item(self)?);
            if !self.eat(",") {
                break;
            }
        }
        if !self.at(close) {
            return Err(self.unexpected(&format!("`,` or `{close}`")));
        }
        self.advance();
        Ok(items)
    }

    /// Runs a parser with struct literals and arrows allowed again, as they
    /// are inside any kind of bracket.
    fn inside_brackets<T>(&mut self, parse: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        let saved = (self.allow_struct_literal, self.allow_arrow);
        self.allow_struct_literal = true;
        self.allow_arrow = true;
        let result = parse(self);
        (self.allow_struct_literal, self.allow_arrow) = saved;
        result
    }

    /// Parses an expression that is followed by a `{` block.
    fn header_expr(&mut self) -> Parsed<Expr> {
        let saved = self.allow_struct_literal;
        self.allow_struct_literal = false;
        let result = self.expr();
        self.allow_struct_literal = saved;
        result
    }

    // ----- Items -----

    fn module(&mut self) -> Parsed<Module> {
        let mut module = Module::default();
        while *self.token() != Token::Eof {
            let is_test = matches!(self.token(), Token::Ident(name) if name == "test")
                && matches!(self.token_at(1), Token::Str(_));
            if is_test {
                module.tests.push(Rc::new(self.test()?));
                continue;
            }
            match self.token() {
                Token::Keyword(Keyword::Import) => module.imports.push(self.import()?),
                Token::Keyword(Keyword::Fn | Keyword::Extern) => {
                    module.functions.push(Rc::new(self.function(true)?));
                }
                Token::Keyword(Keyword::Struct) => {
                    module.structs.push(Rc::new(self.structure()?));
                }
                Token::Keyword(Keyword::Enum) => module.enums.push(Rc::new(self.enumeration()?)),
                Token::Keyword(Keyword::Let | Keyword::Const) => {
                    let mutable = self.at_keyword(Keyword::Let);
                    self.advance();
                    let name = self.name("a variable name")?;
                    let ty = self.optional_type_annotation()?;
                    self.expect("=")?;
                    let value = self.expr()?;
                    module.globals.push(Rc::new(Global {
                        name,
                        mutable,
                        ty,
                        value,
                    }));
                }
                _ => {
                    return Err(self
                        .unexpected("a declaration")
                        .help("code that runs has to be inside a function, like `fn main() { ... }`"))
                }
            }
            self.eat(";");
        }
        Ok(module)
    }

    fn test(&mut self) -> Parsed<Test> {
        let span = self.span();
        self.advance();
        let name = self.plain_string()?;
        let body = self.block()?;
        Ok(Test { name, body, span })
    }

    fn plain_string(&mut self) -> Parsed<String> {
        if let Token::Str(parts) = self.token() {
            if let [StringPart::Text(text)] = parts.as_slice() {
                let text = text.clone();
                self.advance();
                return Ok(text);
            }
            return Err(Diagnostic::new(self.span(), "`{...}` can't be used in this string"));
        }
        Err(self.unexpected("a string"))
    }

    fn import(&mut self) -> Parsed<Import> {
        let start = self.span();
        self.advance();
        let span = self.span();

        // `import json` for standard modules, `import "./file.zolt"` for files.
        if let Token::Ident(_) = self.token() {
            let name = self.name("a module name")?;
            let alias = if self.eat_keyword(Keyword::As) {
                self.name("a name")?
            } else {
                name.clone()
            };
            return Ok(Import {
                path: name.text,
                alias,
                span: start.to(span),
            });
        }

        let path = self.plain_string()?;
        let alias = if self.eat_keyword(Keyword::As) {
            self.name("a name")?
        } else {
            let stem = path.rsplit('/').next().unwrap_or("");
            let stem = stem.trim_end_matches(".zolt").replace('-', "_");
            Name { text: stem, span }
        };
        Ok(Import { path, alias, span })
    }

    fn type_params(&mut self) -> Parsed<Vec<Name>> {
        if self.eat("<") {
            self.list(">", |parser| parser.name("a type parameter"))
        } else {
            Ok(Vec::new())
        }
    }

    fn function(&mut self, needs_types: bool) -> Parsed<Function> {
        let is_extern = self.eat_keyword(Keyword::Extern);
        if !self.eat_keyword(Keyword::Fn) {
            return Err(self.unexpected("`fn`"));
        }
        let name = self.name("a function name")?;
        let type_params = self.type_params()?;
        self.expect("(")?;

        let mut has_self = false;
        let params = self.list(")", |parser| {
            let name = parser.name("a parameter name")?;
            let ty = parser.optional_type_annotation()?;
            if name.text == "self" && ty.is_none() {
                has_self = true;
            } else if ty.is_none() && needs_types {
                return Err(Diagnostic::new(
                    name.span,
                    format!("parameter `{}` needs a type", name.text),
                )
                .help(format!("write it like `{}: int`", name.text)));
            }
            Ok(Param { name, ty })
        })?;
        let return_type = if self.eat("->") {
            Some(self.type_expr()?)
        } else {
            None
        };
        let body = if is_extern { None } else { Some(self.block()?) };
        Ok(Function {
            name,
            type_params,
            has_self,
            params,
            return_type,
            body,
            is_extern,
        })
    }

    fn structure(&mut self) -> Parsed<Struct> {
        self.advance();
        let name = self.name("a struct name")?;
        let type_params = self.type_params()?;
        self.expect("{")?;
        let mut fields = Vec::new();
        let mut methods = Vec::new();
        while !self.eat("}") {
            if self.at_keyword(Keyword::Fn) {
                methods.push(Rc::new(self.function(true)?));
                continue;
            }
            let field_name = self.name("a field, a method or `}`")?;
            self.expect(":")?;
            let ty = self.type_expr()?;
            let default = if self.eat("=") {
                Some(self.expr()?)
            } else {
                None
            };
            fields.push(Field {
                name: field_name,
                ty,
                default,
            });
            self.eat(",");
        }
        Ok(Struct {
            name,
            type_params,
            fields,
            methods,
        })
    }

    fn enumeration(&mut self) -> Parsed<Enum> {
        self.advance();
        let name = self.name("an enum name")?;
        let type_params = self.type_params()?;
        self.expect("{")?;
        let mut variants = Vec::new();
        let mut methods = Vec::new();
        while !self.eat("}") {
            if self.at_keyword(Keyword::Fn) {
                methods.push(Rc::new(self.function(true)?));
                continue;
            }
            let variant_name = self.name("a variant, a method or `}`")?;
            let fields = if self.eat("(") {
                self.list(")", |parser| parser.type_expr())?
            } else {
                Vec::new()
            };
            variants.push(Variant {
                name: variant_name,
                fields,
            });
            self.eat(",");
        }
        Ok(Enum {
            name,
            type_params,
            variants,
            methods,
        })
    }

    // ----- Types -----

    fn optional_type_annotation(&mut self) -> Parsed<Option<TypeExpr>> {
        if self.eat(":") {
            Ok(Some(self.type_expr()?))
        } else {
            Ok(None)
        }
    }

    fn type_expr(&mut self) -> Parsed<TypeExpr> {
        let start = self.span();
        let kind = if self.eat("[") {
            let element = self.type_expr()?;
            self.expect("]")?;
            TypeExprKind::Array(Box::new(element))
        } else if self.eat("{") {
            let key = self.type_expr()?;
            self.expect(":")?;
            let value = self.type_expr()?;
            self.expect("}")?;
            TypeExprKind::Map(Box::new(key), Box::new(value))
        } else if self.eat_keyword(Keyword::Fn) {
            self.expect("(")?;
            let params = self.list(")", |parser| parser.type_expr())?;
            let result = if self.eat("->") {
                self.type_expr()?
            } else {
                TypeExpr {
                    kind: TypeExprKind::Named {
                        module: None,
                        name: Name {
                            text: "void".to_string(),
                            span: start,
                        },
                        arguments: Vec::new(),
                    },
                    span: start,
                }
            };
            return Ok(TypeExpr {
                kind: TypeExprKind::Function(params, Box::new(result)),
                span: start.to(self.previous_span()),
            });
        } else if self.eat("(") {
            // Parentheses group, as in `(fn() -> int)?`.
            let inner = self.type_expr()?;
            self.expect(")")?;
            inner.kind
        } else {
            let mut name = self.name("a type")?;
            let mut module = None;
            if self.eat(".") {
                module = Some(name);
                name = self.name("a type name")?;
            }
            let arguments = if self.at("<") {
                self.advance();
                self.list(">", |parser| parser.type_expr())?
            } else {
                Vec::new()
            };
            TypeExprKind::Named {
                module,
                name,
                arguments,
            }
        };

        let mut ty = TypeExpr {
            kind,
            span: start.to(self.previous_span()),
        };
        loop {
            let kind = if self.at("?") {
                TypeExprKind::Optional(Box::new(ty))
            } else if self.at("!") {
                TypeExprKind::Result(Box::new(ty))
            } else if self.at("??") {
                self.advance();
                return Err(Diagnostic::new(
                    self.previous_span(),
                    "a type can only be optional once",
                ));
            } else {
                return Ok(ty);
            };
            self.advance();
            ty = TypeExpr {
                kind,
                span: start.to(self.previous_span()),
            };
        }
    }

    // ----- Statements -----

    fn block(&mut self) -> Parsed<Block> {
        let open = self.expect("{")?;
        self.inside_brackets(|parser| {
            let mut statements = Vec::new();
            loop {
                while parser.eat(";") {}
                if parser.at("}") {
                    parser.advance();
                    break;
                }
                if *parser.token() == Token::Eof {
                    return Err(Diagnostic::new(open, "this `{` is never closed"));
                }
                statements.push(parser.statement()?);
                if !parser.at("}") && !parser.at(";") && !parser.starts_line() {
                    return Err(parser.unexpected("the end of the line"));
                }
            }
            Ok(Block {
                statements,
                span: open.to(parser.previous_span()),
            })
        })
    }

    fn statement(&mut self) -> Parsed<Stmt> {
        let start = self.span();
        let kind = match self.token() {
            Token::Keyword(Keyword::Let | Keyword::Const) => {
                let mutable = self.at_keyword(Keyword::Let);
                self.advance();
                let name = self.name("a variable name")?;
                let ty = self.optional_type_annotation()?;
                if !self.at("=") {
                    return Err(self
                        .unexpected("`=`")
                        .help("every variable needs a starting value"));
                }
                self.advance();
                StmtKind::Let {
                    name,
                    mutable,
                    ty,
                    value: self.expr()?,
                }
            }
            Token::Keyword(Keyword::While) => {
                self.advance();
                let condition = self.condition()?;
                StmtKind::While {
                    condition,
                    body: self.block()?,
                }
            }
            Token::Keyword(Keyword::For) => {
                self.advance();
                let mut second = self.name("a variable name")?;
                let mut first = None;
                if self.eat(",") {
                    first = Some(second);
                    second = self.name("a variable name")?;
                }
                if !self.eat_keyword(Keyword::In) {
                    return Err(self
                        .unexpected("`in`")
                        .help("loops look like `for item in items` or `for i in 0..10`"));
                }
                let iterable = self.header_expr()?;
                StmtKind::For {
                    first,
                    second,
                    iterable,
                    body: self.block()?,
                }
            }
            Token::Keyword(Keyword::Return) => {
                self.advance();
                let has_value = !self.starts_line()
                    && !self.at("}")
                    && !self.at(";")
                    && !self.at(",")
                    && *self.token() != Token::Eof;
                StmtKind::Return(if has_value { Some(self.expr()?) } else { None })
            }
            Token::Keyword(Keyword::Break) => {
                self.advance();
                StmtKind::Break
            }
            Token::Keyword(Keyword::Continue) => {
                self.advance();
                StmtKind::Continue
            }
            Token::Keyword(Keyword::Spawn) => {
                self.advance();
                let expr = if self.at("{") {
                    let block = self.block()?;
                    Expr {
                        span: block.span,
                        kind: ExprKind::Block(block),
                    }
                } else {
                    self.expr()?
                };
                StmtKind::Spawn(expr)
            }
            // These end at their closing brace instead of continuing as a
            // larger expression.
            Token::Keyword(Keyword::If) => StmtKind::Expr(self.if_expr()?),
            Token::Keyword(Keyword::Match) => StmtKind::Expr(self.match_expr()?),
            Token::Symbol("{") if !self.looks_like_map() => {
                let block = self.block()?;
                StmtKind::Expr(Expr {
                    span: block.span,
                    kind: ExprKind::Block(block),
                })
            }
            _ => {
                let expr = self.expr()?;
                self.assignment_or_expr(expr)?
            }
        };
        Ok(Stmt {
            kind,
            span: start.to(self.previous_span()),
        })
    }

    fn looks_like_map(&self) -> bool {
        (matches!(self.token_at(1), Token::Str(_) | Token::Int(_)) && self.at_ahead(2, ":"))
            || (self.at_ahead(1, "}") && self.at_ahead(2, "."))
    }

    fn assignment_or_expr(&mut self, target: Expr) -> Parsed<StmtKind> {
        let operator = match self.token() {
            Token::Symbol("=") => None,
            Token::Symbol("+=") => Some(BinaryOp::Add),
            Token::Symbol("-=") => Some(BinaryOp::Sub),
            Token::Symbol("*=") => Some(BinaryOp::Mul),
            Token::Symbol("/=") => Some(BinaryOp::Div),
            Token::Symbol("%=") => Some(BinaryOp::Rem),
            _ => return Ok(StmtKind::Expr(target)),
        };
        self.advance();
        let value = self.expr()?;
        Ok(StmtKind::Assign {
            target,
            operator,
            value,
        })
    }

    fn condition(&mut self) -> Parsed<Condition> {
        if self.eat_keyword(Keyword::Let) {
            let name = self.name("a variable name")?;
            self.expect("=")?;
            return Ok(Condition::Let(name, Box::new(self.header_expr()?)));
        }
        let expr = self.header_expr()?;
        if self.at("=") {
            return Err(Diagnostic::new(self.span(), "`=` assigns a value")
                .help("use `==` to compare two values"));
        }
        Ok(Condition::Bool(Box::new(expr)))
    }

    // ----- Expressions -----

    fn expr(&mut self) -> Parsed<Expr> {
        if self.allow_arrow && self.at_closure() {
            return self.closure();
        }
        let start = self.binary(0)?;
        if self.at("..") || self.at("..=") {
            let inclusive = self.at("..=");
            self.advance();
            let end = self.binary(0)?;
            return Ok(Expr {
                span: start.span.to(end.span),
                kind: ExprKind::Range {
                    start: Box::new(start),
                    end: Box::new(end),
                    inclusive,
                },
            });
        }
        Ok(start)
    }

    fn at_closure(&self) -> bool {
        if matches!(self.token(), Token::Ident(_)) {
            return self.at_ahead(1, "=>");
        }
        if !self.at("(") {
            return false;
        }
        let mut depth = 0;
        for index in self.position..self.tokens.len() {
            match self.tokens[index].token {
                Token::Symbol("(" | "[" | "{") => depth += 1,
                Token::Symbol(")" | "]" | "}") => {
                    depth -= 1;
                    if depth == 0 {
                        let next = self.tokens.get(index + 1);
                        return matches!(
                            next.map(|next| &next.token),
                            Some(Token::Symbol("=>"))
                        );
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn closure(&mut self) -> Parsed<Expr> {
        let start = self.span();
        let params = if self.eat("(") {
            self.list(")", |parser| {
                Ok(Param {
                    name: parser.name("a parameter name")?,
                    ty: parser.optional_type_annotation()?,
                })
            })?
        } else {
            vec![Param {
                name: self.name("a parameter name")?,
                ty: None,
            }]
        };
        self.expect("=>")?;
        let body = if self.at("{") && !self.looks_like_map() {
            ClosureBody::Block(self.block()?)
        } else {
            let expr = self.expr()?;
            // `x => total += x` is a statement, so it becomes a block.
            let span = expr.span;
            match self.assignment_or_expr(expr)? {
                StmtKind::Expr(expr) => ClosureBody::Expr(Box::new(expr)),
                kind => {
                    let span = span.to(self.previous_span());
                    ClosureBody::Block(Block {
                        statements: vec![Stmt { kind, span }],
                        span,
                    })
                }
            }
        };
        Ok(Expr {
            kind: ExprKind::Closure {
                params: Rc::new(params),
                body: Rc::new(body),
            },
            span: start.to(self.previous_span()),
        })
    }

    /// The binary operator at the current position, its precedence, and how
    /// many tokens it takes up.
    fn binary_operator(&self) -> Option<(BinaryOp, u8, usize)> {
        let Token::Symbol(symbol) = self.token() else {
            return None;
        };
        // `>>` arrives as two tokens so that `Stack<Stack<int>>` works.
        if *symbol == ">" && self.at_ahead(1, ">") {
            let next = self.tokens[self.position + 1].span;
            if next.start == self.span().end {
                return Some((BinaryOp::ShiftRight, 8, 2));
            }
        }
        let (operator, precedence) = match *symbol {
            "??" => (BinaryOp::Default, 1),
            "||" => (BinaryOp::Or, 2),
            "&&" => (BinaryOp::And, 3),
            "==" => (BinaryOp::Equal, 4),
            "!=" => (BinaryOp::NotEqual, 4),
            "<" => (BinaryOp::Less, 4),
            "<=" => (BinaryOp::LessEqual, 4),
            ">" => (BinaryOp::Greater, 4),
            ">=" => (BinaryOp::GreaterEqual, 4),
            "|" => (BinaryOp::BitOr, 5),
            "^" => (BinaryOp::BitXor, 6),
            "&" => (BinaryOp::BitAnd, 7),
            "<<" => (BinaryOp::ShiftLeft, 8),
            "+" => (BinaryOp::Add, 9),
            // A `-` at the start of a line begins a new statement.
            "-" if !self.starts_line() => (BinaryOp::Sub, 9),
            "*" => (BinaryOp::Mul, 10),
            "/" => (BinaryOp::Div, 10),
            "%" => (BinaryOp::Rem, 10),
            _ => return None,
        };
        Some((operator, precedence, 1))
    }

    fn binary(&mut self, minimum: u8) -> Parsed<Expr> {
        let mut left = self.unary()?;
        while let Some((operator, precedence, width)) = self.binary_operator() {
            if precedence < minimum {
                break;
            }
            for _ in 0..width {
                self.advance();
            }
            let right = self.binary(precedence + 1)?;
            left = Expr {
                span: left.span.to(right.span),
                kind: ExprKind::Binary(operator, Box::new(left), Box::new(right)),
            };
        }
        Ok(left)
    }

    fn unary(&mut self) -> Parsed<Expr> {
        let start = self.span();
        let operator = match self.token() {
            Token::Symbol("-") => UnaryOp::Negate,
            Token::Symbol("!") => UnaryOp::Not,
            Token::Symbol("~") => UnaryOp::BitNot,
            Token::Keyword(Keyword::Try) => {
                self.advance();
                let inner = self.unary()?;
                return Ok(Expr {
                    span: start.to(inner.span),
                    kind: ExprKind::Try(Box::new(inner)),
                });
            }
            _ => return self.postfix(),
        };
        self.advance();
        if operator == UnaryOp::Negate && matches!(self.token(), Token::SmallestInt) {
            let span = start.to(self.span());
            self.advance();
            return Ok(Expr {
                span,
                kind: ExprKind::Int(i64::MIN),
            });
        }
        let operand = self.unary()?;
        let span = start.to(operand.span);
        // Fold negative literals so they can be used as constants.
        let kind = match (operator, &operand.kind) {
            (UnaryOp::Negate, ExprKind::Int(value)) => ExprKind::Int(value.wrapping_neg()),
            (UnaryOp::Negate, ExprKind::Float(value)) => ExprKind::Float(-value),
            _ => ExprKind::Unary(operator, Box::new(operand)),
        };
        Ok(Expr { kind, span })
    }

    fn postfix(&mut self) -> Parsed<Expr> {
        let mut expr = self.primary()?;
        loop {
            let start = expr.span;
            if self.at(".") {
                self.advance();
                let name = self.name("a field or method name")?;
                let arguments = self.explicit_type_arguments();
                // `json.Value { ... }`
                if let ExprKind::Name(module, _) = &expr.kind {
                    let is_type = name.text.starts_with(char::is_uppercase);
                    if is_type && self.at_struct_body() {
                        let ty = TypeExpr {
                            span: start.to(name.span),
                            kind: TypeExprKind::Named {
                                module: Some(Name {
                                    text: module.clone(),
                                    span: start,
                                }),
                                name,
                                arguments,
                            },
                        };
                        expr = self.struct_literal(ty)?;
                        continue;
                    }
                }
                expr = Expr {
                    span: start.to(name.span),
                    kind: ExprKind::Field(Box::new(expr), name, arguments),
                };
            } else if self.at("(") && !self.starts_line() {
                self.advance();
                let arguments =
                    self.inside_brackets(|parser| parser.list(")", |parser| parser.expr()))?;
                expr = Expr {
                    span: start.to(self.previous_span()),
                    kind: ExprKind::Call(Box::new(expr), arguments),
                };
            } else if self.at("[") && !self.starts_line() {
                self.advance();
                let index = self.inside_brackets(|parser| parser.expr())?;
                self.expect("]")?;
                expr = Expr {
                    span: start.to(self.previous_span()),
                    kind: ExprKind::Index(Box::new(expr), Box::new(index)),
                };
            } else {
                return Ok(expr);
            }
        }
    }

    /// True at the `{` of a struct literal such as `User { name: "Sam" }`.
    fn at_struct_body(&self) -> bool {
        self.allow_struct_literal
            && self.at("{")
            && (self.at_ahead(1, "}")
                || (matches!(self.token_at(1), Token::Ident(_))
                    && (self.at_ahead(2, ":") || self.at_ahead(2, ",") || self.at_ahead(2, "}"))))
    }

    fn struct_literal(&mut self, ty: TypeExpr) -> Parsed<Expr> {
        self.expect("{")?;
        let fields = self.inside_brackets(|parser| {
            parser.list("}", |parser| {
                let name = parser.name("a field name")?;
                // `User { name }` is short for `User { name: name }`.
                let value = if parser.eat(":") {
                    parser.expr()?
                } else {
                    Expr {
                        kind: ExprKind::Name(name.text.clone(), Vec::new()),
                        span: name.span,
                    }
                };
                Ok((name, value))
            })
        })?;
        Ok(Expr {
            span: ty.span.to(self.previous_span()),
            kind: ExprKind::Struct { ty, fields },
        })
    }

    /// Tries to read `<int, string>` after a name. Leaves the position alone
    /// when it turns out to be a comparison.
    fn explicit_type_arguments(&mut self) -> Vec<TypeExpr> {
        if !self.at("<") {
            return Vec::new();
        }
        let saved = self.position;
        self.advance();
        if let Ok(arguments) = self.list(">", |parser| parser.type_expr()) {
            if self.at("(") || self.at(".") || self.at_struct_body() {
                return arguments;
            }
        }
        self.position = saved;
        Vec::new()
    }

    fn primary(&mut self) -> Parsed<Expr> {
        let span = self.span();
        let kind = match self.token().clone() {
            Token::Int(value) => {
                self.advance();
                ExprKind::Int(value)
            }
            Token::SmallestInt => return Err(number_too_big(span)),
            Token::Float(value) => {
                self.advance();
                ExprKind::Float(value)
            }
            Token::Str(parts) => {
                self.advance();
                ExprKind::Str(self.interpolation(parts, span)?)
            }
            Token::Keyword(Keyword::True) => {
                self.advance();
                ExprKind::Bool(true)
            }
            Token::Keyword(Keyword::False) => {
                self.advance();
                ExprKind::Bool(false)
            }
            Token::Keyword(Keyword::None) => {
                self.advance();
                ExprKind::None
            }
            Token::Keyword(Keyword::If) => return self.if_expr(),
            Token::Keyword(Keyword::Match) => return self.match_expr(),
            Token::Ident(text) => {
                self.advance();
                let arguments = self.explicit_type_arguments();
                if self.at_struct_body() {
                    let ty = TypeExpr {
                        kind: TypeExprKind::Named {
                            module: None,
                            name: Name { text, span },
                            arguments,
                        },
                        span,
                    };
                    return self.struct_literal(ty);
                }
                ExprKind::Name(text, arguments)
            }
            Token::Symbol("(") => {
                self.advance();
                let inner = self.inside_brackets(|parser| parser.expr())?;
                self.expect(")")?;
                return Ok(Expr {
                    kind: inner.kind,
                    span: span.to(self.previous_span()),
                });
            }
            Token::Symbol("[") => {
                self.advance();
                let items =
                    self.inside_brackets(|parser| parser.list("]", |parser| parser.expr()))?;
                ExprKind::Array(items)
            }
            Token::Symbol("{") => {
                self.advance();
                let entries = self.inside_brackets(|parser| {
                    parser.list("}", |parser| {
                        let key = parser.expr()?;
                        parser.expect(":")?;
                        Ok((key, parser.expr()?))
                    })
                })?;
                ExprKind::Map(entries)
            }
            Token::Keyword(Keyword::Fn) => {
                return Err(self
                    .unexpected("a value")
                    .help("write an inline function with an arrow, like `(x) => x * 2`"))
            }
            _ => return Err(self.unexpected("a value")),
        };
        Ok(Expr {
            kind,
            span: span.to(self.previous_span()),
        })
    }

    fn interpolation(
        &mut self,
        parts: Vec<StringPart>,
        string_span: Span,
    ) -> Parsed<Vec<InterpolationPart>> {
        let mut parsed = Vec::new();
        for part in parts {
            match part {
                StringPart::Text(text) => parsed.push(InterpolationPart::Text(text)),
                StringPart::Code { start, end } => {
                    let tokens =
                        lex_range(self.text, string_span.file, start as usize, end as usize)?;
                    let mut inner = Parser {
                        text: self.text,
                        tokens,
                        position: 0,
                        allow_struct_literal: true,
                        allow_arrow: true,
                    };
                    let expr = inner.expr()?;
                    if *inner.token() != Token::Eof {
                        return Err(inner
                            .unexpected("`}`")
                            .help("to print a literal brace, write `\\{`"));
                    }
                    parsed.push(InterpolationPart::Code(expr));
                }
            }
        }
        Ok(parsed)
    }

    fn if_expr(&mut self) -> Parsed<Expr> {
        let start = self.span();
        self.advance();
        let condition = self.condition()?;
        let then_block = self.block()?;
        let else_block = if self.eat_keyword(Keyword::Else) {
            if self.at_keyword(Keyword::If) {
                let nested = self.if_expr()?;
                let span = nested.span;
                Some(Block {
                    statements: vec![Stmt {
                        kind: StmtKind::Expr(nested),
                        span,
                    }],
                    span,
                })
            } else {
                Some(self.block()?)
            }
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::If {
                condition,
                then_block,
                else_block,
            },
            span: start.to(self.previous_span()),
        })
    }

    fn match_expr(&mut self) -> Parsed<Expr> {
        let start = self.span();
        self.advance();
        let subject = self.header_expr()?;
        self.expect("{")?;
        let arms = self.inside_brackets(|parser| {
            let mut arms = Vec::new();
            while !parser.eat("}") {
                arms.push(parser.match_arm()?);
                parser.eat(",");
            }
            Ok(arms)
        })?;
        Ok(Expr {
            kind: ExprKind::Match {
                subject: Box::new(subject),
                arms,
            },
            span: start.to(self.previous_span()),
        })
    }

    fn match_arm(&mut self) -> Parsed<MatchArm> {
        let pattern = self.pattern()?;
        let guard = if self.eat_keyword(Keyword::If) {
            self.allow_arrow = false;
            let guard = self.expr();
            self.allow_arrow = true;
            Some(guard?)
        } else {
            None
        };
        self.expect("=>")?;
        let body = if self.at("{") && !self.looks_like_map() {
            self.block()?
        } else {
            let statement = self.statement()?;
            Block {
                span: statement.span,
                statements: vec![statement],
            }
        };
        Ok(MatchArm {
            pattern,
            guard,
            body,
        })
    }

    fn pattern(&mut self) -> Parsed<Pattern> {
        let first = self.single_pattern()?;
        if !self.at("|") {
            return Ok(first);
        }
        let start = first.span;
        let mut options = vec![first];
        while self.eat("|") {
            options.push(self.single_pattern()?);
        }
        Ok(Pattern {
            kind: PatternKind::Or(options),
            span: start.to(self.previous_span()),
        })
    }

    fn single_pattern(&mut self) -> Parsed<Pattern> {
        let start = self.span();
        let kind = match self.token().clone() {
            Token::Int(value) => {
                self.advance();
                PatternKind::Int(value)
            }
            Token::SmallestInt => return Err(number_too_big(start)),
            Token::Symbol("-") => {
                self.advance();
                let value = match *self.token() {
                    Token::Int(value) => value,
                    Token::SmallestInt => i64::MIN,
                    _ => return Err(self.unexpected("a number")),
                };
                self.advance();
                PatternKind::Int(value.wrapping_neg())
            }
            Token::Keyword(Keyword::True) => {
                self.advance();
                PatternKind::Bool(true)
            }
            Token::Keyword(Keyword::False) => {
                self.advance();
                PatternKind::Bool(false)
            }
            Token::Keyword(Keyword::None) => {
                self.advance();
                PatternKind::None
            }
            Token::Str(_) => PatternKind::Str(self.plain_string()?),
            Token::Ident(text) if text == "_" => {
                self.advance();
                PatternKind::Wildcard
            }
            Token::Ident(_) => {
                let mut name = self.name("a pattern")?;
                // Accept `Shape.circle(r)` and `shapes.Shape.circle(r)`.
                let mut qualified = false;
                while self.eat(".") {
                    qualified = true;
                    name = self.name("a variant name")?;
                }
                if self.eat("(") {
                    let fields = self.list(")", |parser| parser.pattern())?;
                    PatternKind::Variant { name, fields }
                } else if qualified {
                    PatternKind::Variant {
                        name,
                        fields: Vec::new(),
                    }
                } else {
                    PatternKind::Bind(name)
                }
            }
            _ => return Err(self.unexpected("a pattern")),
        };
        Ok(Pattern {
            kind,
            span: start.to(self.previous_span()),
        })
    }
}
