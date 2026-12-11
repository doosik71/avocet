use avocet_diag::{ByteSpan, Diagnostic, ErrorCode, Patch, SourceFile, SpanRole};
use avocet_lexer::{Token, TokenKind};

use crate::ast::{
    AssertStmt, AssignOp, AssignStmt, BinaryOp, Block, ConstDecl, ContractClause, ContractKind,
    DeferStmt, ElseBranch, EnumDecl, EnumVariant, EnumVariantKind, Expr, ExprKind, ExternFnDecl,
    FieldPattern, FnDecl, FnSignature, ForStmt, ForeignLang, ForeignSource, GenericBound, Ident,
    ImplDecl, InvariantClause, Item, LambdaParam, LetStmt, MapEntry, MatchArm, Param, Path,
    Pattern, PatternKind, Program, ReturnStmt, Stmt, StringPart, StructDecl, StructField,
    StructLitField, TestDecl, TraitDecl, TypeExpr, TypeKind, UnaryOp, UseDecl, WhileStmt,
};

pub(crate) struct Parser<'a> {
    source: &'a SourceFile,
    tokens: Vec<Token>,
    pos: usize,
    allow_struct_lit: bool,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(
        source: &'a SourceFile,
        tokens: Vec<Token>,
        diagnostics: Vec<Diagnostic>,
    ) -> Self {
        Self {
            source,
            tokens,
            pos: 0,
            allow_struct_lit: true,
            diagnostics,
        }
    }

    fn current(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or_else(|| {
            self.tokens
                .last()
                .expect("token stream always ends with Eof")
        })
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.current().kind
    }

    fn peek_offset_kind(&self, offset: usize) -> &TokenKind {
        self.tokens
            .get(self.pos + offset)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    fn is_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    fn bump(&mut self) -> Token {
        let tok = self.current().clone();
        if !matches!(tok.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn prev_span(&self) -> ByteSpan {
        if self.pos > 0 {
            self.tokens[self.pos - 1].span
        } else {
            ByteSpan::point(0)
        }
    }

    fn check(&self, kind: &TokenKind) -> bool {
        self.peek_kind() == kind
    }

    fn eat(&mut self, kind: &TokenKind) -> Option<Token> {
        if self.check(kind) {
            Some(self.bump())
        } else {
            None
        }
    }

    fn expect(&mut self, expected: &TokenKind, code: ErrorCode) -> Option<Token> {
        if self.check(expected) {
            Some(self.bump())
        } else {
            let found = self.current().clone();
            self.emit_error(
                code,
                format!("Expected {}, found {}.", expected.describe(), found.kind),
                found.span,
                format!("expected {} here", expected.describe()),
            );
            None
        }
    }

    fn expect_closing(
        &mut self,
        closing: &TokenKind,
        open_span: ByteSpan,
        open_desc: &str,
    ) -> ByteSpan {
        if let Some(tok) = self.eat(closing) {
            tok.span
        } else {
            let found = self.current().clone();
            self.diagnostics.push(
                Diagnostic::builder(
                    ErrorCode::E1025,
                    format!(
                        "Unclosed delimiter {open_desc}; expected {}, found {}.",
                        closing.describe(),
                        found.kind
                    ),
                )
                .with_span(self.source.diagnostic_span(
                    found.span,
                    SpanRole::Primary,
                    Some(format!("expected {} here", closing.describe())),
                    true,
                ))
                .with_span(self.source.diagnostic_span(
                    open_span,
                    SpanRole::Secondary,
                    Some(format!("opening {open_desc} is here")),
                    false,
                ))
                .build(),
            );
            found.span
        }
    }

    fn emit_error(
        &mut self,
        code: ErrorCode,
        message: impl Into<String>,
        span: ByteSpan,
        label: impl Into<String>,
    ) {
        self.diagnostics.push(
            Diagnostic::builder(code, message)
                .with_span(self.source.diagnostic_span(
                    span,
                    SpanRole::Primary,
                    Some(label.into()),
                    true,
                ))
                .build(),
        );
    }

    fn is_top_level_sync(kind: &TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Pub
                | TokenKind::Async
                | TokenKind::Fn
                | TokenKind::Test
                | TokenKind::Const
                | TokenKind::Use
                | TokenKind::Struct
                | TokenKind::Enum
                | TokenKind::Trait
                | TokenKind::Impl
        )
    }

    fn is_stmt_sync(kind: &TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::RBrace
                | TokenKind::Let
                | TokenKind::Const
                | TokenKind::Return
                | TokenKind::Assert
                | TokenKind::If
                | TokenKind::Match
                | TokenKind::While
                | TokenKind::For
                | TokenKind::Defer
        ) || Self::is_top_level_sync(kind)
    }

    fn synchronize_top_level(&mut self) {
        while !self.is_eof() {
            if Self::is_top_level_sync(self.peek_kind()) {
                break;
            }
            self.bump();
        }
    }

    fn synchronize_stmt(&mut self) {
        while !self.is_eof() {
            if self.current().leading_newline || Self::is_stmt_sync(self.peek_kind()) {
                break;
            }
            self.bump();
        }
    }

    pub(crate) fn parse_program(&mut self) -> Program {
        let start = self.current().span;
        let mut items = Vec::new();

        while !self.is_eof() {
            let before = self.pos;
            if let Some(item) = self.parse_item() {
                items.push(item);
            } else {
                // Guarantee progress on malformed top-level tokens.
                if self.pos == before {
                    self.bump();
                }
                self.synchronize_top_level();
            }
        }

        let end = self.prev_span();
        Program {
            items,
            span: start.merge(end),
        }
    }

    fn parse_item(&mut self) -> Option<Item> {
        let start = self.current().span;
        match self.peek_kind() {
            TokenKind::Use => self.parse_use_decl().map(Item::Use),
            TokenKind::Test => self.parse_test_decl().map(Item::Test),
            TokenKind::Const => self.parse_const_decl(false, start).map(Item::Const),
            TokenKind::Struct => self.parse_struct_decl(false, start).map(Item::Struct),
            TokenKind::Enum => self.parse_enum_decl(false, start).map(Item::Enum),
            TokenKind::Trait => self.parse_trait_decl(false, start).map(Item::Trait),
            TokenKind::Impl => self.parse_impl_decl(start).map(Item::Impl),
            TokenKind::Extern => self.parse_extern_fn_decl(false, start).map(Item::ExternFn),
            TokenKind::Fn | TokenKind::Async => self.parse_fn_decl(false, start).map(Item::Fn),
            TokenKind::Pub => {
                self.bump();
                match self.peek_kind() {
                    TokenKind::Fn | TokenKind::Async => {
                        self.parse_fn_decl(true, start).map(Item::Fn)
                    }
                    TokenKind::Extern => self.parse_extern_fn_decl(true, start).map(Item::ExternFn),
                    TokenKind::Const => self.parse_const_decl(true, start).map(Item::Const),
                    TokenKind::Struct => self.parse_struct_decl(true, start).map(Item::Struct),
                    TokenKind::Enum => self.parse_enum_decl(true, start).map(Item::Enum),
                    TokenKind::Trait => self.parse_trait_decl(true, start).map(Item::Trait),
                    _ => {
                        let found = self.current().clone();
                        self.emit_error(
                            ErrorCode::E1020,
                            format!(
                                "Expected 'fn', 'const', 'struct', 'enum', or 'trait' after 'pub', found {}.",
                                found.kind
                            ),
                            found.span,
                            "expected declaration after 'pub'",
                        );
                        None
                    }
                }
            }
            TokenKind::Ident(name) if name == "class" => {
                let tok = self.bump();
                self.diagnostics.push(
                    Diagnostic::builder(
                        ErrorCode::E1015,
                        "Keyword 'class' does not exist in Avocet; use 'struct', 'trait', and 'impl' instead.",
                    )
                    .with_span(self.source.diagnostic_span(
                        tok.span,
                        SpanRole::Primary,
                        Some("replace 'class' with 'struct' + 'impl'".to_string()),
                        true,
                    ))
                    .with_patch(Patch {
                        patch_id: "p1".to_string(),
                        title: "Replace 'class' with 'struct'".to_string(),
                        strategy: "replace_token".to_string(),
                        confidence: 0.85,
                        safe_auto_apply: false,
                        hint: Some(
                            "Avocet favors composition over inheritance using 'struct' + 'trait' + 'impl'."
                                .to_string(),
                        ),
                        edits: vec![self.source.text_edit(tok.span, "struct")],
                    })
                    .build(),
                );
                None
            }
            _ => {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1020,
                    format!(
                        "Unexpected {} at top level; expected 'fn', 'pub', 'const', 'use', or 'test'.",
                        found.kind
                    ),
                    found.span,
                    "unexpected top-level token",
                );
                None
            }
        }
    }

    fn parse_use_decl(&mut self) -> Option<UseDecl> {
        let use_tok = self.expect(&TokenKind::Use, ErrorCode::E1020)?;

        // RFC-0004 foreign import: `use c "sqlite3.h" [as alias]` / `use py "numpy" [as alias]`.
        if let TokenKind::Ident(lang_name) = self.peek_kind().clone()
            && matches!(lang_name.as_str(), "c" | "py")
            && let TokenKind::StringLit(source) = self.peek_offset_kind(1).clone()
        {
            let lang_tok = self.bump();
            let src_tok = self.bump();
            let lang = if lang_name == "c" {
                ForeignLang::C
            } else {
                ForeignLang::Py
            };
            let alias = if self.eat(&TokenKind::As).is_some() {
                Some(self.parse_ident("alias identifier after 'as'")?)
            } else {
                None
            };
            // The path records the language keyword plus the default alias derived from the
            // header stem / module tail, so non-FFI consumers still see a well-formed path.
            let default_alias = foreign_default_alias(lang, &source);
            let path = Path {
                segments: vec![
                    Ident {
                        name: lang_name,
                        span: lang_tok.span,
                    },
                    Ident {
                        name: default_alias,
                        span: src_tok.span,
                    },
                ],
                span: lang_tok.span.merge(src_tok.span),
            };
            let end = alias.as_ref().map_or(src_tok.span, |a| a.span);
            return Some(UseDecl {
                path,
                alias,
                foreign: Some(ForeignSource {
                    lang,
                    source,
                    source_span: src_tok.span,
                }),
                span: use_tok.span.merge(end),
            });
        }

        let path = self.parse_path()?;
        let alias = if self.eat(&TokenKind::As).is_some() {
            Some(self.parse_ident("alias identifier after 'as'")?)
        } else {
            None
        };
        let end = alias.as_ref().map_or(path.span, |a| a.span);
        Some(UseDecl {
            path,
            alias,
            foreign: None,
            span: use_tok.span.merge(end),
        })
    }

    fn parse_const_decl(&mut self, is_pub: bool, start: ByteSpan) -> Option<ConstDecl> {
        self.expect(&TokenKind::Const, ErrorCode::E1020)?;
        let name = self.parse_ident("constant name")?;
        self.expect(&TokenKind::Colon, ErrorCode::E1022);
        let ty = self.parse_type();
        self.expect(&TokenKind::Eq, ErrorCode::E1020);
        let value = self.parse_expr();
        let span = start.merge(value.span);
        Some(ConstDecl {
            is_pub,
            name,
            ty,
            value,
            span,
        })
    }

    fn parse_struct_decl(&mut self, is_pub: bool, start: ByteSpan) -> Option<StructDecl> {
        self.expect(&TokenKind::Struct, ErrorCode::E1020)?;
        let name = self.parse_ident("struct name")?;
        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };

        let Some(open) = self.expect(&TokenKind::LBrace, ErrorCode::E1024) else {
            return Some(StructDecl {
                is_pub,
                span: start.merge(name.span),
                name,
                generic_params,
                generic_bounds,
                fields: Vec::new(),
                invariants: Vec::new(),
            });
        };

        let mut fields = Vec::new();
        let mut invariants = Vec::new();

        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            if self.check(&TokenKind::Invariant) {
                let inv_tok = self.bump();
                if self.check(&TokenKind::RBrace) || self.is_eof() {
                    let span = self.current().span;
                    self.emit_error(
                        ErrorCode::E1026,
                        "Expected boolean condition expression in 'invariant' clause.",
                        span,
                        "missing invariant condition",
                    );
                } else {
                    let condition = self.parse_expr();
                    let clause_span = inv_tok.span.merge(condition.span);
                    let raw_text = self.source.slice(clause_span).trim().to_string();
                    invariants.push(InvariantClause {
                        condition,
                        raw_text,
                        span: clause_span,
                    });
                }
            } else if let Some(field) = self.parse_struct_field() {
                fields.push(field);
                // Allow optional comma between fields
                self.eat(&TokenKind::Comma);
            }

            if self.pos == before {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1020,
                    format!(
                        "Unexpected {} inside struct '{}'; expected field declaration or 'invariant'.",
                        found.kind, name.name
                    ),
                    found.span,
                    "unexpected token in struct body",
                );
                self.bump();
            }
        }

        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Some(StructDecl {
            is_pub,
            name,
            generic_params,
            generic_bounds,
            fields,
            invariants,
            span: start.merge(close),
        })
    }

    fn parse_struct_field(&mut self) -> Option<StructField> {
        let field_start = self.current().span;
        let is_pub = self.eat(&TokenKind::Pub).is_some();
        let name = self.parse_ident("struct field name")?;
        if self.eat(&TokenKind::Colon).is_none() {
            let found = self.current().clone();
            self.emit_error(
                ErrorCode::E1022,
                format!(
                    "Struct field '{}' requires an explicit type annotation (': Type').",
                    name.name
                ),
                found.span,
                "expected ':' followed by field type",
            );
            return Some(StructField {
                is_pub,
                span: field_start.merge(name.span),
                name,
                ty: TypeExpr {
                    kind: TypeKind::Error,
                    span: found.span,
                },
                default: None,
            });
        }
        let ty = self.parse_type();
        let default = if !self.current().leading_newline && self.eat(&TokenKind::Eq).is_some() {
            Some(self.parse_expr())
        } else {
            None
        };
        let end = default.as_ref().map_or(ty.span, |d| d.span);
        Some(StructField {
            is_pub,
            name,
            ty,
            default,
            span: field_start.merge(end),
        })
    }

    fn parse_enum_decl(&mut self, is_pub: bool, start: ByteSpan) -> Option<EnumDecl> {
        self.expect(&TokenKind::Enum, ErrorCode::E1020)?;
        let name = self.parse_ident("enum name")?;
        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };

        let Some(open) = self.expect(&TokenKind::LBrace, ErrorCode::E1024) else {
            return Some(EnumDecl {
                is_pub,
                span: start.merge(name.span),
                name,
                generic_params,
                generic_bounds,
                variants: Vec::new(),
            });
        };

        let mut variants = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            if let Some(variant) = self.parse_enum_variant() {
                variants.push(variant);
                self.eat(&TokenKind::Comma);
            }
            if self.pos == before {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1020,
                    format!(
                        "Unexpected {} inside enum '{}'; expected variant name.",
                        found.kind, name.name
                    ),
                    found.span,
                    "unexpected token in enum body",
                );
                self.bump();
            }
        }

        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Some(EnumDecl {
            is_pub,
            name,
            generic_params,
            generic_bounds,
            variants,
            span: start.merge(close),
        })
    }

    fn parse_enum_variant(&mut self) -> Option<EnumVariant> {
        let name = self.parse_ident("enum variant name")?;
        let mut end = name.span;
        let kind = if !self.current().leading_newline && self.check(&TokenKind::LParen) {
            let open = self.bump();
            let mut tys = Vec::new();
            while !self.is_eof() && !self.check(&TokenKind::RParen) {
                tys.push(self.parse_type());
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
            }
            end = self.expect_closing(&TokenKind::RParen, open.span, "'('");
            EnumVariantKind::Tuple(tys)
        } else if !self.current().leading_newline && self.check(&TokenKind::LBrace) {
            let open = self.bump();
            let mut fields = Vec::new();
            while !self.is_eof() && !self.check(&TokenKind::RBrace) {
                let before = self.pos;
                if let Some(f) = self.parse_struct_field() {
                    fields.push(f);
                    self.eat(&TokenKind::Comma);
                }
                if self.pos == before {
                    self.bump();
                }
            }
            end = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
            EnumVariantKind::Struct(fields)
        } else {
            EnumVariantKind::Unit
        };

        Some(EnumVariant {
            span: name.span.merge(end),
            name,
            kind,
        })
    }

    fn parse_trait_decl(&mut self, is_pub: bool, start: ByteSpan) -> Option<TraitDecl> {
        self.expect(&TokenKind::Trait, ErrorCode::E1020)?;
        let name = self.parse_ident("trait name")?;
        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };

        let Some(open) = self.expect(&TokenKind::LBrace, ErrorCode::E1024) else {
            return Some(TraitDecl {
                is_pub,
                span: start.merge(name.span),
                name,
                generic_params,
                generic_bounds,
                methods: Vec::new(),
            });
        };

        let mut methods = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            match self.peek_kind() {
                TokenKind::Fn | TokenKind::Async => {
                    if let Some(sig) = self.parse_fn_signature() {
                        methods.push(sig);
                    }
                }
                _ => {
                    let found = self.current().clone();
                    self.emit_error(
                        ErrorCode::E1020,
                        format!(
                            "Expected method signature ('fn') inside trait '{}', found {}.",
                            name.name, found.kind
                        ),
                        found.span,
                        "expected 'fn' method signature",
                    );
                    self.bump();
                }
            }
            if self.pos == before {
                self.bump();
            }
        }

        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Some(TraitDecl {
            is_pub,
            name,
            generic_params,
            generic_bounds,
            methods,
            span: start.merge(close),
        })
    }

    fn parse_fn_signature(&mut self) -> Option<FnSignature> {
        let start = self.current().span;
        let is_async = self.eat(&TokenKind::Async).is_some();
        self.expect(&TokenKind::Fn, ErrorCode::E1020)?;

        let name = match self.parse_ident("method name") {
            Some(id) => id,
            None => Ident {
                name: "<missing>".to_string(),
                span: self.current().span,
            },
        };

        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };

        let params = self.parse_param_list();

        let return_type = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type())
        } else {
            None
        };

        let contracts = self.parse_contract_clauses();
        let end = self.prev_span();

        Some(FnSignature {
            is_async,
            name,
            generic_params,
            generic_bounds,
            params,
            return_type,
            contracts,
            span: start.merge(end),
        })
    }

    fn parse_impl_decl(&mut self, start: ByteSpan) -> Option<ImplDecl> {
        self.expect(&TokenKind::Impl, ErrorCode::E1020)?;
        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };

        let first_ty = self.parse_type();
        let (trait_path, trait_generic_args, target_type) = if self.eat(&TokenKind::For).is_some() {
            let (trait_path, trait_generic_args) = match first_ty.kind {
                TypeKind::Named { path, generic_args } => (Some(path), generic_args),
                _ => {
                    self.emit_error(
                        ErrorCode::E1022,
                        "Expected a trait path before 'for' in 'impl' declaration.",
                        first_ty.span,
                        "expected trait path here",
                    );
                    (None, Vec::new())
                }
            };
            let target = self.parse_type();
            (trait_path, trait_generic_args, target)
        } else {
            (None, Vec::new(), first_ty)
        };

        let Some(open) = self.expect(&TokenKind::LBrace, ErrorCode::E1024) else {
            return Some(ImplDecl {
                span: start.merge(target_type.span),
                generic_params,
                generic_bounds,
                trait_path,
                trait_generic_args,
                target_type,
                methods: Vec::new(),
            });
        };

        let mut methods = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            let method_start = self.current().span;
            match self.peek_kind() {
                TokenKind::Pub => {
                    self.bump();
                    if matches!(self.peek_kind(), TokenKind::Fn | TokenKind::Async) {
                        if let Some(m) = self.parse_fn_decl(true, method_start) {
                            methods.push(m);
                        }
                    } else {
                        let found = self.current().clone();
                        self.emit_error(
                            ErrorCode::E1020,
                            format!(
                                "Expected 'fn' after 'pub' inside 'impl', found {}.",
                                found.kind
                            ),
                            found.span,
                            "expected 'fn' method declaration",
                        );
                        self.bump();
                    }
                }
                TokenKind::Fn | TokenKind::Async => {
                    if let Some(m) = self.parse_fn_decl(false, method_start) {
                        methods.push(m);
                    }
                }
                _ => {
                    let found = self.current().clone();
                    self.emit_error(
                        ErrorCode::E1020,
                        format!(
                            "Expected method declaration ('fn') inside 'impl', found {}.",
                            found.kind
                        ),
                        found.span,
                        "expected 'fn' method declaration",
                    );
                    self.bump();
                }
            }
            if self.pos == before {
                self.bump();
            }
        }

        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Some(ImplDecl {
            generic_params,
            generic_bounds,
            trait_path,
            trait_generic_args,
            target_type,
            methods,
            span: start.merge(close),
        })
    }

    fn parse_param_list(&mut self) -> Vec<Param> {
        let mut params = Vec::new();
        if let Some(lparen) = self.expect(&TokenKind::LParen, ErrorCode::E1020) {
            while !self.is_eof() && !self.check(&TokenKind::RParen) {
                let before = self.pos;
                if let Some(param) = self.parse_param() {
                    params.push(param);
                } else if self.pos == before {
                    self.bump();
                }

                if self.eat(&TokenKind::Comma).is_none() {
                    if !self.check(&TokenKind::RParen)
                        && !self.check(&TokenKind::LBrace)
                        && !self.check(&TokenKind::Arrow)
                    {
                        let found = self.current().clone();
                        self.emit_error(
                            ErrorCode::E1020,
                            format!(
                                "Expected ',' or ')' in parameter list, found {}.",
                                found.kind
                            ),
                            found.span,
                            "expected ',' or ')'",
                        );
                        // Recover up to `,`, `)`, `{`, or `->`
                        while !self.is_eof()
                            && !matches!(
                                self.peek_kind(),
                                TokenKind::Comma
                                    | TokenKind::RParen
                                    | TokenKind::LBrace
                                    | TokenKind::Arrow
                            )
                        {
                            self.bump();
                        }
                        self.eat(&TokenKind::Comma);
                    } else {
                        break;
                    }
                }
            }
            self.expect_closing(&TokenKind::RParen, lparen.span, "'('");
        }
        params
    }

    fn parse_contract_clauses(&mut self) -> Vec<ContractClause> {
        let mut contracts = Vec::new();
        while matches!(self.peek_kind(), TokenKind::Requires | TokenKind::Ensures) {
            let clause_start = self.current().span;
            let kind = match self.bump().kind {
                TokenKind::Requires => ContractKind::Requires,
                TokenKind::Ensures => ContractKind::Ensures,
                _ => unreachable!(),
            };
            if self.check(&TokenKind::LBrace)
                || self.check(&TokenKind::Requires)
                || self.check(&TokenKind::Ensures)
                || self.is_eof()
            {
                let span = self.current().span;
                self.emit_error(
                    ErrorCode::E1026,
                    "Expected boolean condition expression in contract clause.",
                    span,
                    "missing contract condition",
                );
                contracts.push(ContractClause {
                    kind,
                    condition: Expr {
                        kind: ExprKind::Error,
                        span,
                    },
                    raw_text: self.source.slice(clause_start).trim().to_string(),
                    span: clause_start,
                });
                continue;
            }
            let condition = self.parse_expr_no_struct_lit();
            let clause_span = clause_start.merge(condition.span);
            let raw_text = self.source.slice(clause_span).trim().to_string();
            contracts.push(ContractClause {
                kind,
                condition,
                raw_text,
                span: clause_span,
            });
        }
        contracts
    }

    fn parse_fn_decl(&mut self, is_pub: bool, start: ByteSpan) -> Option<FnDecl> {
        let is_async = self.eat(&TokenKind::Async).is_some();
        self.expect(&TokenKind::Fn, ErrorCode::E1020)?;

        let name = match self.parse_ident("function name") {
            Some(id) => id,
            None => Ident {
                name: "<missing>".to_string(),
                span: self.current().span,
            },
        };

        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };

        let params = self.parse_param_list();

        let return_type = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type())
        } else {
            None
        };

        let contracts = self.parse_contract_clauses();

        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block()
        } else {
            let found = self.current().clone();
            self.emit_error(
                ErrorCode::E1024,
                format!(
                    "Expected function body block '{{ ... }}', found {}.",
                    found.kind
                ),
                found.span,
                "expected '{' to start function body",
            );
            Block {
                stmts: Vec::new(),
                tail_expr: None,
                span: found.span,
            }
        };

        let span = start.merge(body.span);
        Some(FnDecl {
            is_pub,
            is_async,
            name,
            generic_params,
            generic_bounds,
            params,
            return_type,
            contracts,
            body,
            span,
        })
    }

    fn parse_extern_fn_decl(&mut self, is_pub: bool, start: ByteSpan) -> Option<ExternFnDecl> {
        self.expect(&TokenKind::Extern, ErrorCode::E1020)?;
        let is_async = self.eat(&TokenKind::Async).is_some();
        self.expect(&TokenKind::Fn, ErrorCode::E1020)?;
        let name = self.parse_ident("external function name")?;
        let (generic_params, generic_bounds) = if self.check(&TokenKind::Lt) {
            self.parse_generic_params()
        } else {
            (Vec::new(), Vec::new())
        };
        let params = self.parse_param_list();
        let return_type = if self.eat(&TokenKind::Arrow).is_some() {
            Some(self.parse_type())
        } else {
            None
        };
        let contracts = self.parse_contract_clauses();
        let end = self.prev_span();
        let signature = FnSignature {
            is_async,
            name,
            generic_params,
            generic_bounds,
            params,
            return_type,
            contracts,
            span: start.merge(end),
        };
        Some(ExternFnDecl {
            is_pub,
            signature,
            span: start.merge(end),
        })
    }

    fn parse_generic_params(&mut self) -> (Vec<Ident>, Vec<GenericBound>) {
        let mut params = Vec::new();
        let mut bounds = Vec::new();
        let Some(open) = self.eat(&TokenKind::Lt) else {
            return (params, bounds);
        };
        while !self.is_eof() && !self.check(&TokenKind::Gt) {
            let before = self.pos;
            if let Some(id) = self.parse_ident("generic type parameter") {
                if self.eat(&TokenKind::Colon).is_some() {
                    let mut traits = Vec::new();
                    let mut bound_end = id.span;
                    if let Some(first_trait) = self.parse_path() {
                        bound_end = first_trait.span;
                        traits.push(first_trait);
                        while self.eat(&TokenKind::Plus).is_some() {
                            if let Some(next_trait) = self.parse_path() {
                                bound_end = next_trait.span;
                                traits.push(next_trait);
                            } else {
                                break;
                            }
                        }
                    }
                    if !traits.is_empty() {
                        bounds.push(GenericBound {
                            span: id.span.merge(bound_end),
                            param: id.clone(),
                            traits,
                        });
                    }
                }
                params.push(id);
            } else if self.pos == before {
                self.bump();
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect_closing(&TokenKind::Gt, open.span, "'<'");
        (params, bounds)
    }

    fn parse_param(&mut self) -> Option<Param> {
        // Method receiver shorthand: `mut self` or `self`
        if self.check(&TokenKind::Mut)
            && matches!(self.peek_offset_kind(1), TokenKind::Ident(s) if s == "self")
        {
            let mut_tok = self.bump();
            let self_tok = self.bump();
            let span = mut_tok.span.merge(self_tok.span);
            return Some(Param {
                name: Ident {
                    name: "self".to_string(),
                    span: self_tok.span,
                },
                is_mut: true,
                is_self: true,
                ty: TypeExpr {
                    kind: TypeKind::SelfType,
                    span: self_tok.span,
                },
                default: None,
                span,
            });
        }
        if matches!(self.peek_kind(), TokenKind::Ident(s) if s == "self")
            && !matches!(self.peek_offset_kind(1), TokenKind::Colon)
        {
            let self_tok = self.bump();
            return Some(Param {
                name: Ident {
                    name: "self".to_string(),
                    span: self_tok.span,
                },
                is_mut: false,
                is_self: true,
                ty: TypeExpr {
                    kind: TypeKind::SelfType,
                    span: self_tok.span,
                },
                default: None,
                span: self_tok.span,
            });
        }

        let name = self.parse_ident("parameter name")?;
        let is_self = name.name == "self";
        if self.eat(&TokenKind::Colon).is_none() {
            let found = self.current().clone();
            self.emit_error(
                ErrorCode::E1022,
                format!(
                    "Function parameter '{}' requires an explicit type annotation (': Type').",
                    name.name
                ),
                found.span,
                "expected ':' followed by parameter type",
            );
            return Some(Param {
                span: name.span,
                name,
                is_mut: false,
                is_self,
                ty: TypeExpr {
                    kind: TypeKind::Error,
                    span: found.span,
                },
                default: None,
            });
        }
        let is_mut = self.eat(&TokenKind::Mut).is_some();
        let ty = self.parse_type();
        let default = if self.eat(&TokenKind::Eq).is_some() {
            Some(self.parse_expr())
        } else {
            None
        };
        let end = default.as_ref().map_or(ty.span, |d| d.span);
        Some(Param {
            span: name.span.merge(end),
            name,
            is_mut,
            is_self,
            ty,
            default,
        })
    }

    fn parse_test_decl(&mut self) -> Option<TestDecl> {
        let test_tok = self.expect(&TokenKind::Test, ErrorCode::E1028)?;
        let (name, name_span) = match self.peek_kind().clone() {
            TokenKind::StringLit(s) => {
                let tok = self.bump();
                (s, tok.span)
            }
            other => {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1028,
                    format!("Expected string literal test name after 'test', found {other}."),
                    found.span,
                    "expected test name string literal, e.g. test \"my test\" { ... }",
                );
                if !matches!(found.kind, TokenKind::LBrace | TokenKind::Eof) {
                    self.bump();
                }
                ("<unnamed>".to_string(), found.span)
            }
        };

        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block()
        } else {
            let found = self.current().clone();
            self.emit_error(
                ErrorCode::E1024,
                format!("Expected test block '{{ ... }}', found {}.", found.kind),
                found.span,
                "expected '{' to start test body",
            );
            Block {
                stmts: Vec::new(),
                tail_expr: None,
                span: found.span,
            }
        };

        let span = test_tok.span.merge(body.span);
        Some(TestDecl {
            name,
            name_span,
            body,
            span,
        })
    }

    fn parse_ident(&mut self, expected_desc: &str) -> Option<Ident> {
        match self.peek_kind().clone() {
            TokenKind::Ident(name) => {
                let tok = self.bump();
                Some(Ident {
                    name,
                    span: tok.span,
                })
            }
            // RFC-0004: the `ffi` keyword doubles as the built-in namespace head in paths
            // (`ffi.Ptr<T>`, `ffi.View<str>`, `ffi.PinGuard<T>`).
            TokenKind::Ffi if matches!(self.peek_offset_kind(1), TokenKind::Dot) => {
                let tok = self.bump();
                Some(Ident {
                    name: "ffi".to_string(),
                    span: tok.span,
                })
            }
            _ => {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1021,
                    format!("Expected {expected_desc}, found {}.", found.kind),
                    found.span,
                    format!("expected {expected_desc}"),
                );
                None
            }
        }
    }

    fn parse_path(&mut self) -> Option<Path> {
        let first = self.parse_ident("path identifier")?;
        let mut segments = vec![first];
        while self.eat(&TokenKind::Dot).is_some() {
            if let Some(seg) = self.parse_ident("path segment after '.'") {
                segments.push(seg);
            } else {
                break;
            }
        }
        let span = segments
            .first()
            .unwrap()
            .span
            .merge(segments.last().unwrap().span);
        Some(Path { segments, span })
    }

    fn parse_type(&mut self) -> TypeExpr {
        let start = self.current().span;
        let mut ty = match self.peek_kind() {
            TokenKind::LBracket => {
                let open = self.bump();
                let elem = self.parse_type();
                let close = self.expect_closing(&TokenKind::RBracket, open.span, "'['");
                TypeExpr {
                    kind: TypeKind::List(Box::new(elem)),
                    span: start.merge(close),
                }
            }
            TokenKind::LBrace => {
                let open = self.bump();
                let key = self.parse_type();
                self.expect(&TokenKind::Colon, ErrorCode::E1022);
                let value = self.parse_type();
                let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
                TypeExpr {
                    kind: TypeKind::Map {
                        key: Box::new(key),
                        value: Box::new(value),
                    },
                    span: start.merge(close),
                }
            }
            TokenKind::LParen => {
                let open = self.bump();
                let mut elems = Vec::new();
                while !self.is_eof() && !self.check(&TokenKind::RParen) {
                    elems.push(self.parse_type());
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                }
                let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                TypeExpr {
                    kind: TypeKind::Tuple(elems),
                    span: start.merge(close),
                }
            }
            TokenKind::Fn => {
                self.bump();
                let mut params = Vec::new();
                if let Some(open) = self.expect(&TokenKind::LParen, ErrorCode::E1022) {
                    while !self.is_eof() && !self.check(&TokenKind::RParen) {
                        params.push(self.parse_type());
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    self.expect_closing(&TokenKind::RParen, open.span, "'('");
                }
                let return_type = if self.eat(&TokenKind::Arrow).is_some() {
                    Some(Box::new(self.parse_type()))
                } else {
                    None
                };
                let end = return_type.as_ref().map_or(self.prev_span(), |rt| rt.span);
                TypeExpr {
                    kind: TypeKind::Fn {
                        params,
                        return_type,
                    },
                    span: start.merge(end),
                }
            }
            // `ffi.Ptr<T>` / `ffi.View<T>`: `parse_path` accepts the `ffi` keyword as path head.
            TokenKind::Ident(_) | TokenKind::Ffi
                if !matches!(self.peek_kind(), TokenKind::Ffi)
                    || matches!(self.peek_offset_kind(1), TokenKind::Dot) =>
            {
                let path = self.parse_path().expect("peeked Ident");
                let mut generic_args = Vec::new();
                let mut end = path.span;
                if let Some(open) = self.eat(&TokenKind::Lt) {
                    while !self.is_eof() && !self.check(&TokenKind::Gt) {
                        generic_args.push(self.parse_type());
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    end = self.expect_closing(&TokenKind::Gt, open.span, "'<'");
                }
                if path.segments.len() == 1
                    && path.segments[0].name == "Self"
                    && generic_args.is_empty()
                {
                    TypeExpr {
                        kind: TypeKind::SelfType,
                        span: start.merge(end),
                    }
                } else {
                    TypeExpr {
                        kind: TypeKind::Named { path, generic_args },
                        span: start.merge(end),
                    }
                }
            }
            _ => {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1022,
                    format!("Expected type annotation, found {}.", found.kind),
                    found.span,
                    "expected a type here",
                );
                TypeExpr {
                    kind: TypeKind::Error,
                    span: found.span,
                }
            }
        };

        // Optional type suffix `T?`
        while let Some(q) = self.eat(&TokenKind::Question) {
            let span = ty.span.merge(q.span);
            ty = TypeExpr {
                kind: TypeKind::Optional(Box::new(ty)),
                span,
            };
        }

        ty
    }

    fn parse_block(&mut self) -> Block {
        let Some(open) = self.expect(&TokenKind::LBrace, ErrorCode::E1024) else {
            return Block {
                stmts: Vec::new(),
                tail_expr: None,
                span: self.current().span,
            };
        };

        let mut stmts = Vec::new();
        let mut tail_expr = None;

        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            match self.peek_kind() {
                TokenKind::Let => {
                    if let Some(stmt) = self.parse_let_stmt() {
                        stmts.push(Stmt::Let(stmt));
                    } else {
                        self.synchronize_stmt();
                    }
                }
                TokenKind::Const => {
                    let start = self.current().span;
                    if let Some(decl) = self.parse_const_decl(false, start) {
                        stmts.push(Stmt::Const(decl));
                    } else {
                        self.synchronize_stmt();
                    }
                }
                TokenKind::Return => {
                    let stmt = self.parse_return_stmt();
                    stmts.push(Stmt::Return(stmt));
                }
                TokenKind::Assert => {
                    let stmt = self.parse_assert_stmt();
                    stmts.push(Stmt::Assert(stmt));
                }
                TokenKind::While => {
                    let stmt = self.parse_while_stmt();
                    stmts.push(Stmt::While(stmt));
                }
                TokenKind::For => {
                    let stmt = self.parse_for_stmt();
                    stmts.push(Stmt::For(stmt));
                }
                TokenKind::Defer => {
                    let stmt = self.parse_defer_stmt();
                    stmts.push(Stmt::Defer(stmt));
                }
                _ => {
                    let expr = self.parse_expr();
                    if let Some(op) = self.try_eat_assign_op() {
                        let valid_target = matches!(
                            expr.kind,
                            ExprKind::Ident(_)
                                | ExprKind::Field { .. }
                                | ExprKind::Index { .. }
                                | ExprKind::Error
                        );
                        if !valid_target {
                            self.emit_error(
                                ErrorCode::E1029,
                                "Invalid assignment target; expected variable, field, or index expression.",
                                expr.span,
                                "cannot assign to this expression",
                            );
                        }
                        let value = self.parse_expr();
                        let span = expr.span.merge(value.span);
                        stmts.push(Stmt::Assign(AssignStmt {
                            target: expr,
                            op,
                            value,
                            span,
                        }));
                    } else if self.check(&TokenKind::RBrace) {
                        tail_expr = Some(Box::new(expr));
                        break;
                    } else {
                        stmts.push(Stmt::Expr(expr));
                    }
                }
            }

            // Guarantee forward progress on any parse failure.
            if self.pos == before {
                self.bump();
                self.synchronize_stmt();
            }
        }

        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Block {
            stmts,
            tail_expr,
            span: open.span.merge(close),
        }
    }

    fn try_eat_assign_op(&mut self) -> Option<AssignOp> {
        if self.current().leading_newline {
            return None;
        }
        let op = match self.peek_kind() {
            TokenKind::Eq => AssignOp::Assign,
            TokenKind::PlusEq => AssignOp::AddAssign,
            TokenKind::MinusEq => AssignOp::SubAssign,
            TokenKind::StarEq => AssignOp::MulAssign,
            TokenKind::SlashEq => AssignOp::DivAssign,
            _ => return None,
        };
        self.bump();
        Some(op)
    }

    fn parse_let_stmt(&mut self) -> Option<LetStmt> {
        let let_tok = self.expect(&TokenKind::Let, ErrorCode::E1020)?;
        let is_mut = self.eat(&TokenKind::Mut).is_some();
        // `let (a, b) = …` / `let Some(x) = …`: a pattern in place of a single name. HIR
        // accepts the irrefutable ones (tuples, bindings, `_`).
        let destructures = matches!(self.peek_kind(), TokenKind::LParen)
            || matches!(self.peek_kind(), TokenKind::Ident(_))
                && matches!(
                    self.peek_offset_kind(1),
                    TokenKind::LParen | TokenKind::Dot | TokenKind::LBrace
                );
        let (name, pattern) = if destructures {
            let pattern = self.parse_pattern();
            let name = Ident {
                name: String::new(),
                span: pattern.span,
            };
            (name, Some(pattern))
        } else {
            (self.parse_ident("variable name after 'let'")?, None)
        };
        let ty = if self.eat(&TokenKind::Colon).is_some() {
            Some(self.parse_type())
        } else {
            None
        };
        if self.eat(&TokenKind::Eq).is_none() {
            let found = self.current().clone();
            self.emit_error(
                ErrorCode::E1020,
                format!(
                    "Expected '=' to initialize variable '{}', found {}.",
                    name.name, found.kind
                ),
                found.span,
                "expected '=' and initializer expression",
            );
            return Some(LetStmt {
                span: let_tok.span.merge(name.span),
                is_mut,
                name,
                pattern,
                ty,
                value: Expr {
                    kind: ExprKind::Error,
                    span: found.span,
                },
            });
        }
        let value = self.parse_expr();
        let span = let_tok.span.merge(value.span);
        Some(LetStmt {
            is_mut,
            name,
            pattern,
            ty,
            value,
            span,
        })
    }

    fn parse_return_stmt(&mut self) -> ReturnStmt {
        let ret_tok = self.bump();
        let has_value = !self.is_eof()
            && !self.check(&TokenKind::RBrace)
            && !self.check(&TokenKind::RParen)
            && !self.check(&TokenKind::RBracket)
            && !self.check(&TokenKind::Comma)
            && !self.current().leading_newline;

        let value = if has_value {
            Some(self.parse_expr())
        } else {
            None
        };
        let end = value.as_ref().map_or(ret_tok.span, |v| v.span);
        ReturnStmt {
            value,
            span: ret_tok.span.merge(end),
        }
    }

    fn parse_assert_stmt(&mut self) -> AssertStmt {
        let assert_tok = self.bump();
        let condition = self.parse_expr();
        let message = if !self.current().leading_newline && self.eat(&TokenKind::Comma).is_some() {
            Some(self.parse_expr())
        } else {
            None
        };
        let end = message.as_ref().map_or(condition.span, |m| m.span);
        AssertStmt {
            condition,
            message,
            span: assert_tok.span.merge(end),
        }
    }

    fn parse_while_stmt(&mut self) -> WhileStmt {
        let while_tok = self.bump();
        let condition = if self.check(&TokenKind::LBrace) || self.is_eof() {
            let span = self.current().span;
            self.emit_error(
                ErrorCode::E1023,
                "Expected loop condition expression after 'while'.",
                span,
                "missing 'while' condition",
            );
            Expr {
                kind: ExprKind::Error,
                span,
            }
        } else {
            self.parse_expr_no_struct_lit()
        };
        let body = self.parse_block();
        let span = while_tok.span.merge(body.span);
        WhileStmt {
            condition,
            body,
            span,
        }
    }

    fn parse_for_stmt(&mut self) -> ForStmt {
        let for_tok = self.bump();
        let pattern =
            if self.check(&TokenKind::In) || self.check(&TokenKind::LBrace) || self.is_eof() {
                let span = self.current().span;
                self.emit_error(
                    ErrorCode::E1023,
                    "Expected loop variable pattern after 'for'.",
                    span,
                    "missing pattern after 'for'",
                );
                Pattern {
                    kind: PatternKind::Error,
                    span,
                }
            } else {
                self.parse_pattern()
            };

        self.expect(&TokenKind::In, ErrorCode::E1020);

        let iterable = if self.check(&TokenKind::LBrace) || self.is_eof() {
            let span = self.current().span;
            self.emit_error(
                ErrorCode::E1023,
                "Expected iterable expression after 'in' in 'for' loop.",
                span,
                "missing iterable expression",
            );
            Expr {
                kind: ExprKind::Error,
                span,
            }
        } else {
            self.parse_expr_no_struct_lit()
        };

        let body = self.parse_block();
        let span = for_tok.span.merge(body.span);
        ForStmt {
            pattern,
            iterable,
            body,
            span,
        }
    }

    fn parse_defer_stmt(&mut self) -> DeferStmt {
        let defer_tok = self.bump();
        let body = if self.is_eof()
            || self.check(&TokenKind::RBrace)
            || (self.current().leading_newline && !self.check(&TokenKind::LBrace))
        {
            let span = self.current().span;
            self.emit_error(
                ErrorCode::E1023,
                "Expected block or cleanup expression after 'defer'.",
                span,
                "missing 'defer' body",
            );
            Expr {
                kind: ExprKind::Error,
                span,
            }
        } else {
            self.parse_expr()
        };
        let span = defer_tok.span.merge(body.span);
        DeferStmt { body, span }
    }

    fn parse_expr_no_struct_lit(&mut self) -> Expr {
        let prev = self.allow_struct_lit;
        self.allow_struct_lit = false;
        let expr = self.parse_expr();
        self.allow_struct_lit = prev;
        expr
    }

    fn parse_expr(&mut self) -> Expr {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Expr {
        let mut lhs = self.parse_prefix_expr();

        loop {
            // Postfix operators
            if let Some(updated) = self.try_parse_postfix(lhs.clone()) {
                lhs = updated;
                continue;
            }

            // Infix binary operators
            let Some((op, l_bp, r_bp, forbidden_pipe_pipe_span)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }

            self.bump();
            if let Some(bad_span) = forbidden_pipe_pipe_span {
                self.diagnostics.push(
                    Diagnostic::builder(
                        ErrorCode::E1012,
                        "Logical operator '||' is forbidden in Avocet; use 'or' instead.",
                    )
                    .with_span(self.source.diagnostic_span(
                        bad_span,
                        SpanRole::Primary,
                        Some("replace '||' with 'or'".to_string()),
                        true,
                    ))
                    .with_patch(Patch {
                        patch_id: "p1".to_string(),
                        title: "Replace '||' with 'or'".to_string(),
                        strategy: "replace_token".to_string(),
                        confidence: 0.99,
                        safe_auto_apply: true,
                        hint: None,
                        edits: vec![self.source.text_edit(bad_span, "or")],
                    })
                    .build(),
                );
            }

            let rhs = self.parse_expr_bp(r_bp);
            let span = lhs.span.merge(rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary {
                    op,
                    left: Box::new(lhs),
                    right: Box::new(rhs),
                },
                span,
            };
        }

        lhs
    }

    fn peek_infix_op(&self) -> Option<(BinaryOp, u8, u8, Option<ByteSpan>)> {
        let tok = self.current();
        let entry = match tok.kind {
            TokenKind::QuestionQuestion => (BinaryOp::Coalesce, 10, 11, None),
            TokenKind::Or => (BinaryOp::Or, 20, 21, None),
            TokenKind::PipePipe => (BinaryOp::Or, 20, 21, Some(tok.span)),
            TokenKind::And => (BinaryOp::And, 30, 31, None),
            TokenKind::EqEq => (BinaryOp::Eq, 40, 41, None),
            TokenKind::BangEq => (BinaryOp::Ne, 40, 41, None),
            TokenKind::Lt => (BinaryOp::Lt, 50, 51, None),
            TokenKind::LtEq => (BinaryOp::Le, 50, 51, None),
            TokenKind::Gt => (BinaryOp::Gt, 50, 51, None),
            TokenKind::GtEq => (BinaryOp::Ge, 50, 51, None),
            TokenKind::Plus => (BinaryOp::Add, 60, 61, None),
            TokenKind::Minus => {
                // Avoid eating a leading `-` on a brand new line as binary subtraction when it's not clearly continuing.
                if tok.leading_newline {
                    return None;
                }
                (BinaryOp::Sub, 60, 61, None)
            }
            TokenKind::Star => (BinaryOp::Mul, 70, 71, None),
            TokenKind::Slash => (BinaryOp::Div, 70, 71, None),
            TokenKind::Percent => (BinaryOp::Mod, 70, 71, None),
            _ => return None,
        };
        Some(entry)
    }

    fn try_parse_postfix(&mut self, lhs: Expr) -> Option<Expr> {
        match self.peek_kind() {
            TokenKind::LParen if !self.current().leading_newline => {
                let open = self.bump();
                let mut args = Vec::new();
                while !self.is_eof() && !self.check(&TokenKind::RParen) {
                    let before = self.pos;
                    args.push(self.parse_expr());
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    if self.pos == before {
                        break;
                    }
                }
                let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                let span = lhs.span.merge(close);
                Some(Expr {
                    kind: ExprKind::Call {
                        callee: Box::new(lhs),
                        generic_args: Vec::new(),
                        args,
                    },
                    span,
                })
            }
            TokenKind::Lt
                if !self.current().leading_newline
                    && matches!(lhs.kind, ExprKind::Ident(_) | ExprKind::Field { .. })
                    && self.looks_like_generic_call(lhs.span.end == self.current().span.start) =>
            {
                let lt_open = self.bump();
                let mut generic_args = Vec::new();
                while !self.is_eof() && !self.check(&TokenKind::Gt) {
                    let before = self.pos;
                    generic_args.push(self.parse_type());
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    if self.pos == before {
                        break;
                    }
                }
                self.expect_closing(&TokenKind::Gt, lt_open.span, "'<'");
                // `Box<str> { value: "a" }`: a struct literal with explicit type arguments.
                if self.check(&TokenKind::LBrace) {
                    let path = expr_to_path(&lhs)?;
                    return Some(self.parse_struct_lit_body(path, generic_args));
                }
                let open = self.expect(&TokenKind::LParen, ErrorCode::E1020)?;
                let mut args = Vec::new();
                while !self.is_eof() && !self.check(&TokenKind::RParen) {
                    let before = self.pos;
                    args.push(self.parse_expr());
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    if self.pos == before {
                        break;
                    }
                }
                let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                let span = lhs.span.merge(close);
                Some(Expr {
                    kind: ExprKind::Call {
                        callee: Box::new(lhs),
                        generic_args,
                        args,
                    },
                    span,
                })
            }
            TokenKind::LBracket if !self.current().leading_newline => {
                let open = self.bump();
                let index = self.parse_expr();
                let close = self.expect_closing(&TokenKind::RBracket, open.span, "'['");
                let span = lhs.span.merge(close);
                Some(Expr {
                    kind: ExprKind::Index {
                        base: Box::new(lhs),
                        index: Box::new(index),
                    },
                    span,
                })
            }
            TokenKind::Dot => {
                self.bump();
                let field = match self.peek_kind().clone() {
                    TokenKind::IntLit(idx) => {
                        let tok = self.bump();
                        Ident {
                            name: idx,
                            span: tok.span,
                        }
                    }
                    _ => match self.parse_ident("field or method name after '.'") {
                        Some(id) => id,
                        None => Ident {
                            name: "<missing>".to_string(),
                            span: self.current().span,
                        },
                    },
                };
                let span = lhs.span.merge(field.span);
                Some(Expr {
                    kind: ExprKind::Field {
                        base: Box::new(lhs),
                        field,
                    },
                    span,
                })
            }
            TokenKind::Question if !self.current().leading_newline => {
                let q = self.bump();
                let span = lhs.span.merge(q.span);
                Some(Expr {
                    kind: ExprKind::Try(Box::new(lhs)),
                    span,
                })
            }
            TokenKind::LBrace
                if self.allow_struct_lit
                    && !self.current().leading_newline
                    && self.looks_like_struct_lit_body() =>
            {
                let path = expr_to_path(&lhs)?;
                Some(self.parse_struct_lit_body(path, Vec::new()))
            }
            _ => None,
        }
    }

    /// The `{ field: value, ... }` of a struct literal, at its `{`.
    fn parse_struct_lit_body(&mut self, path: Path, generic_args: Vec<TypeExpr>) -> Expr {
        let open = self.bump();
        let prev_allow = self.allow_struct_lit;
        self.allow_struct_lit = true;
        let mut fields = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            if let Some(field_name) = self.parse_ident("struct field name") {
                self.expect(&TokenKind::Colon, ErrorCode::E1020);
                let value = self.parse_expr();
                let fspan = field_name.span.merge(value.span);
                fields.push(StructLitField {
                    name: field_name,
                    value,
                    span: fspan,
                });
                self.eat(&TokenKind::Comma);
            } else if self.pos == before {
                self.bump();
            }
        }
        self.allow_struct_lit = prev_allow;
        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        let span = path.span.merge(close);
        Expr {
            kind: ExprKind::StructLit {
                path,
                generic_args,
                fields,
            },
            span,
        }
    }

    fn looks_like_struct_lit_body(&self) -> bool {
        if !self.check(&TokenKind::LBrace) {
            return false;
        }
        match self.peek_offset_kind(1) {
            TokenKind::RBrace => true,
            TokenKind::Ident(_) => matches!(self.peek_offset_kind(2), TokenKind::Colon),
            _ => false,
        }
    }

    fn looks_like_generic_call(&self, adjacent: bool) -> bool {
        if !self.check(&TokenKind::Lt) {
            return false;
        }
        let mut depth: usize = 0;
        let mut offset: usize = 0;
        loop {
            match self.peek_offset_kind(offset) {
                TokenKind::Lt => {
                    depth += 1;
                }
                TokenKind::Gt => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                    if depth == 0 {
                        if offset <= 1 {
                            return false;
                        }
                        let after = self.tokens.get(self.pos + offset + 1);
                        return match after {
                            Some(tok) if tok.leading_newline => false,
                            Some(tok) if tok.kind == TokenKind::LParen => true,
                            // `Box<str> { value: … }` / `Empty<T> {}`
                            Some(tok) if tok.kind == TokenKind::LBrace => {
                                self.allow_struct_lit
                                    && match self.peek_offset_kind(offset + 2) {
                                        TokenKind::RBrace => true,
                                        TokenKind::Ident(_) => matches!(
                                            self.peek_offset_kind(offset + 3),
                                            TokenKind::Colon
                                        ),
                                        _ => false,
                                    }
                            }
                            _ => false,
                        };
                    }
                }
                TokenKind::Ident(_)
                | TokenKind::Dot
                | TokenKind::Comma
                | TokenKind::LBracket
                | TokenKind::RBracket
                | TokenKind::Question => {}
                TokenKind::LParen
                | TokenKind::RParen
                | TokenKind::LBrace
                | TokenKind::RBrace
                | TokenKind::Colon
                    if adjacent => {}
                _ => return false,
            }
            offset += 1;
        }
    }

    fn parse_prefix_expr(&mut self) -> Expr {
        match self.peek_kind().clone() {
            TokenKind::If => self.parse_if_expr(),
            TokenKind::Match => self.parse_match_expr(),
            TokenKind::Async => {
                let async_tok = self.bump();
                let block = self.parse_block();
                let span = async_tok.span.merge(block.span);
                Expr {
                    kind: ExprKind::AsyncBlock(block),
                    span,
                }
            }
            TokenKind::Ffi if matches!(self.peek_offset_kind(1), TokenKind::LBrace) => {
                let ffi_tok = self.bump();
                let block = self.parse_block();
                let span = ffi_tok.span.merge(block.span);
                Expr {
                    kind: ExprKind::FfiBlock(block),
                    span,
                }
            }
            TokenKind::Ffi if matches!(self.peek_offset_kind(1), TokenKind::Dot) => {
                let tok = self.bump();
                Expr {
                    kind: ExprKind::Ident(Ident {
                        name: "ffi".to_string(),
                        span: tok.span,
                    }),
                    span: tok.span,
                }
            }
            TokenKind::Return => {
                let ret = self.parse_return_stmt();
                Expr {
                    kind: ExprKind::Return(ret.value.map(Box::new)),
                    span: ret.span,
                }
            }
            TokenKind::PipePipe => self.parse_lambda_zero_args(),
            TokenKind::Pipe => self.parse_lambda_expr(),
            TokenKind::LBrace => {
                if self.looks_like_map_lit() {
                    self.parse_map_lit()
                } else {
                    let block = self.parse_block();
                    let span = block.span;
                    Expr {
                        kind: ExprKind::Block(block),
                        span,
                    }
                }
            }
            TokenKind::Not => {
                let op_tok = self.bump();
                let operand = self.parse_expr_bp(80);
                let span = op_tok.span.merge(operand.span);
                Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        operand: Box::new(operand),
                    },
                    span,
                }
            }
            TokenKind::Minus => {
                let op_tok = self.bump();
                let operand = self.parse_expr_bp(80);
                let span = op_tok.span.merge(operand.span);
                Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        operand: Box::new(operand),
                    },
                    span,
                }
            }
            TokenKind::Await => {
                let op_tok = self.bump();
                let operand = self.parse_expr_bp(80);
                let span = op_tok.span.merge(operand.span);
                Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Await,
                        operand: Box::new(operand),
                    },
                    span,
                }
            }
            TokenKind::Old => self.parse_old_expr(),
            TokenKind::IntLit(v) => {
                let tok = self.bump();
                Expr {
                    kind: ExprKind::IntLit(v),
                    span: tok.span,
                }
            }
            TokenKind::FloatLit(v) => {
                let tok = self.bump();
                Expr {
                    kind: ExprKind::FloatLit(v),
                    span: tok.span,
                }
            }
            TokenKind::StringLit(v) => {
                let tok = self.bump();
                self.parse_string_or_interp(v, tok.span)
            }
            TokenKind::True => {
                let tok = self.bump();
                Expr {
                    kind: ExprKind::BoolLit(true),
                    span: tok.span,
                }
            }
            TokenKind::False => {
                let tok = self.bump();
                Expr {
                    kind: ExprKind::BoolLit(false),
                    span: tok.span,
                }
            }
            TokenKind::None => {
                let tok = self.bump();
                Expr {
                    kind: ExprKind::NoneLit,
                    span: tok.span,
                }
            }
            TokenKind::Ident(name) => {
                let tok = self.bump();
                if matches!(name.as_str(), "try" | "catch" | "throw" | "finally") {
                    self.diagnostics.push(
                        Diagnostic::builder(
                            ErrorCode::E1014,
                            format!(
                                "Exception keyword '{name}' does not exist in Avocet; use 'Result<T, E>', '?', and 'match' instead."
                            ),
                        )
                        .with_span(self.source.diagnostic_span(
                            tok.span,
                            SpanRole::Primary,
                            Some(format!("'{name}' is forbidden; Avocet has no exceptions")),
                            true,
                        ))
                        .build(),
                    );
                    return Expr {
                        kind: ExprKind::Error,
                        span: tok.span,
                    };
                }
                if matches!(name.as_str(), "null" | "nil" | "None") {
                    self.diagnostics.push(
                        Diagnostic::builder(
                            ErrorCode::E1013,
                            format!(
                                "'{name}' is forbidden in Avocet; use lowercase 'none' for empty optional values."
                            ),
                        )
                        .with_span(self.source.diagnostic_span(
                            tok.span,
                            SpanRole::Primary,
                            Some(format!("replace '{name}' with 'none'")),
                            true,
                        ))
                        .with_patch(Patch {
                            patch_id: "p1".to_string(),
                            title: format!("Replace '{name}' with 'none'"),
                            strategy: "replace_token".to_string(),
                            confidence: 0.99,
                            safe_auto_apply: true,
                            hint: None,
                            edits: vec![self.source.text_edit(tok.span, "none")],
                        })
                        .build(),
                    );
                    return Expr {
                        kind: ExprKind::NoneLit,
                        span: tok.span,
                    };
                }
                Expr {
                    kind: ExprKind::Ident(Ident {
                        name,
                        span: tok.span,
                    }),
                    span: tok.span,
                }
            }
            TokenKind::LParen => {
                let open = self.bump();
                let prev_allow = self.allow_struct_lit;
                self.allow_struct_lit = true;
                if let Some(close) = self.eat(&TokenKind::RParen) {
                    self.allow_struct_lit = prev_allow;
                    return Expr {
                        kind: ExprKind::TupleLit(Vec::new()),
                        span: open.span.merge(close.span),
                    };
                }
                let first = self.parse_expr();
                let res = if self.eat(&TokenKind::Comma).is_some() {
                    let mut elems = vec![first];
                    while !self.is_eof() && !self.check(&TokenKind::RParen) {
                        elems.push(self.parse_expr());
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                    }
                    let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                    Expr {
                        kind: ExprKind::TupleLit(elems),
                        span: open.span.merge(close),
                    }
                } else {
                    let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                    Expr {
                        kind: first.kind,
                        span: open.span.merge(close),
                    }
                };
                self.allow_struct_lit = prev_allow;
                res
            }
            TokenKind::LBracket => {
                let open = self.bump();
                let mut elems = Vec::new();
                while !self.is_eof() && !self.check(&TokenKind::RBracket) {
                    let before = self.pos;
                    elems.push(self.parse_expr());
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    if self.pos == before {
                        break;
                    }
                }
                let close = self.expect_closing(&TokenKind::RBracket, open.span, "'['");
                Expr {
                    kind: ExprKind::ListLit(elems),
                    span: open.span.merge(close),
                }
            }
            _ => {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1023,
                    format!("Expected expression, found {}.", found.kind),
                    found.span,
                    "expected an expression here",
                );
                // Consume unexpected token only if it's not a structural boundary.
                if !matches!(
                    found.kind,
                    TokenKind::RBrace
                        | TokenKind::RParen
                        | TokenKind::RBracket
                        | TokenKind::Comma
                        | TokenKind::Eof
                ) && !self.is_stmt_or_item_boundary()
                {
                    self.bump();
                }
                Expr {
                    kind: ExprKind::Error,
                    span: found.span,
                }
            }
        }
    }

    fn looks_like_map_lit(&self) -> bool {
        if !self.check(&TokenKind::LBrace) {
            return false;
        }
        match self.peek_offset_kind(1) {
            // Explicit empty map literal `{:}`
            TokenKind::Colon => matches!(self.peek_offset_kind(2), TokenKind::RBrace),
            // Key followed immediately by `:` (e.g. `{"timeout": 30}`, `{1: "a"}`, `{k: v}`)
            TokenKind::StringLit(_)
            | TokenKind::IntLit(_)
            | TokenKind::FloatLit(_)
            | TokenKind::True
            | TokenKind::False
            | TokenKind::Ident(_) => matches!(self.peek_offset_kind(2), TokenKind::Colon),
            _ => false,
        }
    }

    fn parse_map_lit(&mut self) -> Expr {
        let open = self.bump();
        let prev_allow = self.allow_struct_lit;
        self.allow_struct_lit = true;

        // Explicit empty map `{:}`
        if self.check(&TokenKind::Colon) && matches!(self.peek_offset_kind(1), TokenKind::RBrace) {
            self.bump();
            let close = self.bump();
            self.allow_struct_lit = prev_allow;
            return Expr {
                kind: ExprKind::MapLit(Vec::new()),
                span: open.span.merge(close.span),
            };
        }

        let mut entries = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            let key = self.parse_expr();
            self.expect(&TokenKind::Colon, ErrorCode::E1020);
            let value = self.parse_expr();
            let span = key.span.merge(value.span);
            entries.push(MapEntry { key, value, span });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
            if self.pos == before {
                self.bump();
            }
        }
        self.allow_struct_lit = prev_allow;
        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Expr {
            kind: ExprKind::MapLit(entries),
            span: open.span.merge(close),
        }
    }

    fn parse_lambda_zero_args(&mut self) -> Expr {
        let pipes = self.bump();
        let prev_allow = self.allow_struct_lit;
        self.allow_struct_lit = true;
        let body = self.parse_expr();
        self.allow_struct_lit = prev_allow;
        let span = pipes.span.merge(body.span);
        Expr {
            kind: ExprKind::Lambda {
                params: Vec::new(),
                body: Box::new(body),
            },
            span,
        }
    }

    fn parse_lambda_expr(&mut self) -> Expr {
        let open = self.bump();
        let mut params = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::Pipe) {
            let before = self.pos;
            if let Some(name) = self.parse_ident("lambda parameter name") {
                let (is_mut, ty, end) = if self.eat(&TokenKind::Colon).is_some() {
                    let is_mut = self.eat(&TokenKind::Mut).is_some();
                    let ty = self.parse_type();
                    let end = ty.span;
                    (is_mut, Some(ty), end)
                } else {
                    (false, None, name.span)
                };
                params.push(LambdaParam {
                    span: name.span.merge(end),
                    name,
                    is_mut,
                    ty,
                });
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
            if self.pos == before {
                self.bump();
            }
        }
        let closed = self.check(&TokenKind::Pipe);
        let close_span = self.expect_closing(&TokenKind::Pipe, open.span, "'|'");
        let prev_allow = self.allow_struct_lit;
        self.allow_struct_lit = true;
        let body = if !closed && (self.is_eof() || self.is_stmt_or_item_boundary()) {
            Expr {
                kind: ExprKind::Error,
                span: close_span,
            }
        } else {
            self.parse_expr()
        };
        self.allow_struct_lit = prev_allow;
        let span = open.span.merge(body.span);
        Expr {
            kind: ExprKind::Lambda {
                params,
                body: Box::new(body),
            },
            span,
        }
    }

    fn parse_match_expr(&mut self) -> Expr {
        let match_tok = self.bump();
        let scrutinee = if self.check(&TokenKind::LBrace) || self.is_eof() {
            let span = self.current().span;
            self.emit_error(
                ErrorCode::E1023,
                "Expected scrutinee expression after 'match'.",
                span,
                "missing 'match' expression",
            );
            Expr {
                kind: ExprKind::Error,
                span,
            }
        } else {
            self.parse_expr_no_struct_lit()
        };
        let Some(open) = self.expect(&TokenKind::LBrace, ErrorCode::E1024) else {
            return Expr {
                span: match_tok.span.merge(scrutinee.span),
                kind: ExprKind::Match {
                    scrutinee: Box::new(scrutinee),
                    arms: Vec::new(),
                },
            };
        };

        let prev_allow = self.allow_struct_lit;
        self.allow_struct_lit = true;
        let mut arms = Vec::new();

        while !self.is_eof() && !self.check(&TokenKind::RBrace) {
            let before = self.pos;
            let pattern = self.parse_pattern();
            let guard = if self.eat(&TokenKind::If).is_some() {
                Some(self.parse_expr())
            } else {
                None
            };
            if self
                .expect(&TokenKind::FatArrow, ErrorCode::E1020)
                .is_none()
            {
                // Recover to next line or '}' so subsequent arms still parse.
                while !self.is_eof()
                    && !self.check(&TokenKind::RBrace)
                    && !self.current().leading_newline
                {
                    self.bump();
                }
                if self.pos == before {
                    self.bump();
                }
                continue;
            }
            let body = self.parse_expr();
            let arm_span = pattern.span.merge(body.span);
            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span: arm_span,
            });
            self.eat(&TokenKind::Comma);
            if self.pos == before {
                self.bump();
            }
        }

        self.allow_struct_lit = prev_allow;
        let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
        Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: match_tok.span.merge(close),
        }
    }

    fn parse_pattern(&mut self) -> Pattern {
        let start = self.current().span;
        match self.peek_kind().clone() {
            TokenKind::Ident(ref s) if s == "_" => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::Wildcard,
                    span: tok.span,
                }
            }
            TokenKind::IntLit(v) => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::IntLit(v),
                    span: tok.span,
                }
            }
            TokenKind::FloatLit(v) => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::FloatLit(v),
                    span: tok.span,
                }
            }
            TokenKind::Minus => {
                let minus = self.bump();
                match self.peek_kind().clone() {
                    TokenKind::IntLit(v) => {
                        let tok = self.bump();
                        Pattern {
                            kind: PatternKind::IntLit(format!("-{v}")),
                            span: minus.span.merge(tok.span),
                        }
                    }
                    TokenKind::FloatLit(v) => {
                        let tok = self.bump();
                        Pattern {
                            kind: PatternKind::FloatLit(format!("-{v}")),
                            span: minus.span.merge(tok.span),
                        }
                    }
                    other => {
                        let found = self.current().clone();
                        self.emit_error(
                            ErrorCode::E1023,
                            format!(
                                "Expected numeric literal after '-' in pattern, found {other}."
                            ),
                            found.span,
                            "expected integer or float literal",
                        );
                        Pattern {
                            kind: PatternKind::Error,
                            span: minus.span.merge(found.span),
                        }
                    }
                }
            }
            TokenKind::StringLit(v) => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::StringLit(v),
                    span: tok.span,
                }
            }
            TokenKind::True => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::BoolLit(true),
                    span: tok.span,
                }
            }
            TokenKind::False => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::BoolLit(false),
                    span: tok.span,
                }
            }
            TokenKind::None => {
                let tok = self.bump();
                Pattern {
                    kind: PatternKind::NoneLit,
                    span: tok.span,
                }
            }
            TokenKind::LParen => {
                let open = self.bump();
                let mut elems = Vec::new();
                while !self.is_eof() && !self.check(&TokenKind::RParen) {
                    let before = self.pos;
                    elems.push(self.parse_pattern());
                    if self.eat(&TokenKind::Comma).is_none() {
                        break;
                    }
                    if self.pos == before {
                        self.bump();
                    }
                }
                let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                Pattern {
                    kind: PatternKind::Tuple(elems),
                    span: open.span.merge(close),
                }
            }
            TokenKind::Ident(_) => {
                let path = self.parse_path().expect("peeked Ident");
                if let Some(open) = self.eat(&TokenKind::LParen) {
                    let mut args = Vec::new();
                    while !self.is_eof() && !self.check(&TokenKind::RParen) {
                        let before = self.pos;
                        args.push(self.parse_pattern());
                        if self.eat(&TokenKind::Comma).is_none() {
                            break;
                        }
                        if self.pos == before {
                            self.bump();
                        }
                    }
                    let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
                    Pattern {
                        span: start.merge(close),
                        kind: PatternKind::Variant { path, args },
                    }
                } else if let Some(open) = self.eat(&TokenKind::LBrace) {
                    let mut fields = Vec::new();
                    while !self.is_eof() && !self.check(&TokenKind::RBrace) {
                        let before = self.pos;
                        if let Some(fname) = self.parse_ident("pattern field name") {
                            let (pat, end) = if self.eat(&TokenKind::Colon).is_some() {
                                let p = self.parse_pattern();
                                let end = p.span;
                                (Some(p), end)
                            } else {
                                (None, fname.span)
                            };
                            fields.push(FieldPattern {
                                span: fname.span.merge(end),
                                name: fname,
                                pattern: pat,
                            });
                            self.eat(&TokenKind::Comma);
                        } else if self.pos == before {
                            self.bump();
                        }
                    }
                    let close = self.expect_closing(&TokenKind::RBrace, open.span, "'{'");
                    Pattern {
                        span: start.merge(close),
                        kind: PatternKind::Struct { path, fields },
                    }
                } else if path.segments.len() > 1 {
                    let span = path.span;
                    Pattern {
                        kind: PatternKind::Variant {
                            path,
                            args: Vec::new(),
                        },
                        span,
                    }
                } else {
                    let ident = path.segments.into_iter().next().expect("non-empty path");
                    let span = ident.span;
                    Pattern {
                        kind: PatternKind::Ident(ident),
                        span,
                    }
                }
            }
            _ => {
                let found = self.current().clone();
                self.emit_error(
                    ErrorCode::E1023,
                    format!("Expected pattern in 'match' arm, found {}.", found.kind),
                    found.span,
                    "expected a pattern here",
                );
                if !matches!(
                    found.kind,
                    TokenKind::FatArrow | TokenKind::RBrace | TokenKind::Eof
                ) {
                    self.bump();
                }
                Pattern {
                    kind: PatternKind::Error,
                    span: found.span,
                }
            }
        }
    }

    fn is_stmt_or_item_boundary(&self) -> bool {
        Self::is_stmt_sync(self.peek_kind())
            || matches!(
                self.peek_kind(),
                TokenKind::Requires | TokenKind::Ensures | TokenKind::Invariant
            )
    }

    fn parse_old_expr(&mut self) -> Expr {
        let old_tok = self.bump();
        let Some(open) = self.eat(&TokenKind::LParen) else {
            let found = self.current().clone();
            if !found.leading_newline
                && !matches!(
                    found.kind,
                    TokenKind::LBrace | TokenKind::RBrace | TokenKind::Eof
                )
            {
                let recovered = self.parse_prefix_expr();
                let raw_inner = self.source.slice(recovered.span).trim().to_string();
                let full_span = old_tok.span.merge(recovered.span);
                self.diagnostics.push(
                    Diagnostic::builder(
                        ErrorCode::E1027,
                        format!("Expected '(' after 'old', found {}.", found.kind),
                    )
                    .with_span(self.source.diagnostic_span(
                        found.span,
                        SpanRole::Primary,
                        Some("expected 'old(<expr>)'".to_string()),
                        true,
                    ))
                    .with_patch(Patch {
                        patch_id: "p1".to_string(),
                        title: format!("Wrap '{raw_inner}' in parentheses: old({raw_inner})"),
                        strategy: "wrap_parens".to_string(),
                        confidence: 0.95,
                        safe_auto_apply: true,
                        hint: None,
                        edits: vec![
                            self.source
                                .text_edit(full_span, format!("old({raw_inner})")),
                        ],
                    })
                    .build(),
                );
                return Expr {
                    kind: ExprKind::Old {
                        raw_text: self.source.slice(full_span).trim().to_string(),
                        inner: Box::new(recovered),
                    },
                    span: full_span,
                };
            }
            self.emit_error(
                ErrorCode::E1027,
                format!("Expected '(' after 'old', found {}.", found.kind),
                found.span,
                "expected 'old(<expr>)'",
            );
            return Expr {
                kind: ExprKind::Error,
                span: old_tok.span,
            };
        };
        let inner = self.parse_expr();
        let close = self.expect_closing(&TokenKind::RParen, open.span, "'('");
        let span = old_tok.span.merge(close);
        let raw_text = self.source.slice(span).trim().to_string();
        Expr {
            kind: ExprKind::Old {
                inner: Box::new(inner),
                raw_text,
            },
            span,
        }
    }

    fn parse_if_expr(&mut self) -> Expr {
        let if_tok = self.bump();
        let condition = if self.check(&TokenKind::LBrace) || self.is_eof() {
            let span = self.current().span;
            self.emit_error(
                ErrorCode::E1023,
                "Expected condition expression after 'if'.",
                span,
                "missing 'if' condition",
            );
            Expr {
                kind: ExprKind::Error,
                span,
            }
        } else {
            self.parse_expr_no_struct_lit()
        };
        let then_branch = self.parse_block();
        let mut end = then_branch.span;

        let else_branch = if self.eat(&TokenKind::Else).is_some() {
            if self.check(&TokenKind::If) {
                let else_if = self.parse_if_expr();
                end = else_if.span;
                Some(ElseBranch::If(Box::new(else_if)))
            } else {
                let else_block = self.parse_block();
                end = else_block.span;
                Some(ElseBranch::Block(else_block))
            }
        } else {
            None
        };

        // Sanity check unused helper avoidance:
        let _ = self.peek_offset_kind(0);

        Expr {
            kind: ExprKind::If {
                condition: Box::new(condition),
                then_branch,
                else_branch,
            },
            span: if_tok.span.merge(end),
        }
    }

    /// Parses string literals with native `{expr}` / `{expr:fmt}` interpolation and `{{`/`}}` escapes.
    fn parse_string_or_interp(&mut self, fallback_val: String, span: ByteSpan) -> Expr {
        let raw = self.source.slice(span);
        // If string contains no braces at all, fast-path plain StringLit.
        if !raw.contains('{') && !raw.contains('}') {
            return Expr {
                kind: ExprKind::StringLit(fallback_val),
                span,
            };
        }

        let inner_start = if raw.starts_with('"') {
            span.start + 1
        } else {
            span.start
        };
        let inner_end = if raw.len() >= 2 && raw.ends_with('"') {
            span.end - 1
        } else {
            span.end
        };
        if inner_start > inner_end {
            return Expr {
                kind: ExprKind::StringLit(fallback_val),
                span,
            };
        }

        let content = self.source.content();
        let inner = &content[inner_start..inner_end];
        let mut parts: Vec<StringPart> = Vec::new();
        let mut lit_buf = String::new();
        let mut has_expr = false;

        let mut i = 0usize;
        let bytes = inner.as_bytes();
        while i < inner.len() {
            let ch = inner[i..].chars().next().unwrap();
            match ch {
                '\\' => {
                    // The lexer already reported an invalid escape (`E1005`); keep its text.
                    match avocet_lexer::decode_escape(&inner[i + 1..]) {
                        Ok((ch, len)) => {
                            lit_buf.push(ch);
                            i += 1 + len;
                        }
                        Err((_, len)) => {
                            lit_buf.push_str(&inner[i..i + 1 + len]);
                            i += 1 + len;
                        }
                    }
                }
                '{' => {
                    // Escaped `{{` -> literal `{`
                    if i + 1 < inner.len() && bytes[i + 1] == b'{' {
                        lit_buf.push('{');
                        i += 2;
                        continue;
                    }
                    let open_abs = inner_start + i;
                    // Find matching closing `}`
                    let mut j = i + 1;
                    let mut brace_depth = 1usize;
                    let mut in_nested_str = false;
                    while j < inner.len() && brace_depth > 0 {
                        let c = inner[j..].chars().next().unwrap();
                        if in_nested_str {
                            if c == '\\' {
                                j += 1;
                                if let Some(next_c) = inner[j..].chars().next() {
                                    j += next_c.len_utf8();
                                }
                                continue;
                            }
                            if c == '"' {
                                in_nested_str = false;
                            }
                        } else {
                            match c {
                                '"' => in_nested_str = true,
                                '{' => brace_depth += 1,
                                '}' => brace_depth -= 1,
                                _ => {}
                            }
                        }
                        j += c.len_utf8();
                    }

                    // `"{xs.join(\",\")}"`: an escaped quote is not a nested string literal.
                    if let Some(rel) = inner[i + 1..j.min(inner.len())].find("\\\"")
                        && !inner[i + 1..i + 1 + rel].contains('"')
                    {
                        let at = inner_start + i + 1 + rel;
                        self.emit_error(
                            ErrorCode::E1030,
                            "Escaped quote inside a string interpolation; write the nested string literal with plain quotes, as in \"{xs.join(\",\")}\".",
                            ByteSpan::new(at, at + 2),
                            "use '\"' here instead of '\\\"'",
                        );
                        break;
                    }

                    if brace_depth > 0 {
                        let err_span = ByteSpan::new(open_abs, inner_end);
                        self.emit_error(
                            ErrorCode::E1030,
                            "Unclosed '{' in string interpolation; expected closing '}' or escape as '{{'.",
                            err_span,
                            "missing closing '}'",
                        );
                        break;
                    }

                    let close_rel = j - 1; // index of `}`
                    let interp_span = ByteSpan::new(open_abs, inner_start + j);
                    let expr_abs_start = inner_start + i + 1;
                    let expr_abs_end = inner_start + close_rel;
                    let segment = &content[expr_abs_start..expr_abs_end];

                    // Split optional top-level `:format_spec`
                    let (expr_end_abs, format_spec) = match find_top_level_colon(segment) {
                        Some(colon_rel) => {
                            let spec = segment[colon_rel + 1..].trim().to_string();
                            if spec.is_empty() {
                                self.emit_error(
                                    ErrorCode::E1030,
                                    "Empty format specifier after ':' in string interpolation.",
                                    ByteSpan::new(expr_abs_start + colon_rel, expr_abs_end),
                                    "expected format specifier such as '.2'",
                                );
                            }
                            (expr_abs_start + colon_rel, Some(spec))
                        }
                        None => (expr_abs_end, None),
                    };

                    let expr_slice = &content[expr_abs_start..expr_end_abs];
                    if expr_slice.trim().is_empty() {
                        self.emit_error(
                            ErrorCode::E1030,
                            "Empty string interpolation '{}'; expected an expression.",
                            interp_span,
                            "expected expression inside '{...}'",
                        );
                    } else {
                        if !lit_buf.is_empty() {
                            parts.push(StringPart::Literal(std::mem::take(&mut lit_buf)));
                        }
                        let sub_lex =
                            avocet_lexer::lex_range(self.source, expr_abs_start, expr_end_abs);
                        let mut sub_parser =
                            Parser::new(self.source, sub_lex.tokens, sub_lex.diagnostics);
                        let expr = sub_parser.parse_expr();
                        if !sub_parser.is_eof() {
                            let extra = sub_parser.current().clone();
                            sub_parser.emit_error(
                                ErrorCode::E1030,
                                format!("Unexpected {} inside string interpolation.", extra.kind),
                                extra.span,
                                "unexpected token in interpolation",
                            );
                        }
                        self.diagnostics.extend(sub_parser.diagnostics);
                        parts.push(StringPart::Expr {
                            expr: Box::new(expr),
                            format_spec,
                            span: interp_span,
                        });
                        has_expr = true;
                    }

                    i = j;
                }
                '}' => {
                    if i + 1 < inner.len() && bytes[i + 1] == b'}' {
                        lit_buf.push('}');
                        i += 2;
                        continue;
                    }
                    let err_span = ByteSpan::new(inner_start + i, inner_start + i + 1);
                    self.emit_error(
                        ErrorCode::E1030,
                        "Unmatched '}' in string literal; escape literal braces as '}}'.",
                        err_span,
                        "unexpected '}'",
                    );
                    lit_buf.push('}');
                    i += 1;
                }
                other => {
                    lit_buf.push(other);
                    i += other.len_utf8();
                }
            }
        }

        if !has_expr {
            return Expr {
                kind: ExprKind::StringLit(lit_buf),
                span,
            };
        }
        if !lit_buf.is_empty() {
            parts.push(StringPart::Literal(lit_buf));
        }
        Expr {
            kind: ExprKind::StringInterp(parts),
            span,
        }
    }
}

fn expr_to_path(expr: &Expr) -> Option<Path> {
    let mut segments = Vec::new();
    let mut cur = expr;
    loop {
        match &cur.kind {
            ExprKind::Ident(id) => {
                segments.push(id.clone());
                break;
            }
            ExprKind::Field { base, field } => {
                segments.push(field.clone());
                cur = base;
            }
            _ => return None,
        }
    }
    segments.reverse();
    let span = segments.first()?.span.merge(segments.last()?.span);
    Some(Path { segments, span })
}

fn find_top_level_colon(segment: &str) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut in_str = false;
    let mut prev_escape = false;
    for (idx, ch) in segment.char_indices() {
        if in_str {
            if prev_escape {
                prev_escape = false;
            } else if ch == '\\' {
                prev_escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            ':' if paren == 0 && bracket == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

/// Derives the default namespace alias of a foreign import: the header file stem for C
/// (`"sqlite3.h"` → `sqlite3`, `"sys/stat.h"` → `stat`) and the last dotted segment for Python
/// (`"numpy"` → `numpy`, `"torch.nn"` → `nn`). Non-identifier characters become `_`.
pub fn foreign_default_alias(lang: ForeignLang, source: &str) -> String {
    let tail = match lang {
        ForeignLang::C => {
            let file = source.rsplit(['/', '\\']).next().unwrap_or(source);
            file.split('.').next().unwrap_or(file)
        }
        ForeignLang::Py => source.rsplit('.').next().unwrap_or(source),
    };
    let mut out: String = tail
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}
