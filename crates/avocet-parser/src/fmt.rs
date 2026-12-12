//! Canonical, idempotent AST formatter ("One Obvious Way") for Avocet (`.avo`).

use avocet_diag::{Diagnostic, SourceFile};

use crate::ast::{
    AssertStmt, AssignOp, AssignStmt, BinaryOp, Block, ConstDecl, ContractClause, ContractKind,
    DeferStmt, ElseBranch, EnumDecl, EnumVariant, EnumVariantKind, Expr, ExprKind, ExternFnDecl,
    FieldPattern, FnDecl, FnSignature, ForStmt, GenericBound, Ident, ImplDecl, Item, LambdaParam,
    LetStmt, MapEntry, MatchArm, Param, Path, Pattern, PatternKind, Program, ReturnStmt, Stmt,
    StringPart, StructDecl, StructField, TestDecl, TraitDecl, TypeExpr, TypeKind, UnaryOp, UseDecl,
    WhileStmt,
};

/// Parses and formats an Avocet source file into canonical form.
///
/// Refuses to format files containing lexical or syntax errors so broken code is never mangled.
pub fn format_source(source: &SourceFile) -> Result<String, Vec<Diagnostic>> {
    let parsed = crate::parse(source);
    if parsed.has_errors() {
        return Err(parsed.diagnostics);
    }
    if source.content().starts_with("#!") && !source.content().contains('\n') {
        return Ok(source.content().to_owned());
    }
    let comments = collect_comments(source);
    let mut f = Formatter::new();
    f.source_text = source.content();
    f.comments = comments;
    f.fmt_program(&parsed.program);
    f.flush_comments_before(usize::MAX);
    Ok(f.finish())
}

/// A source comment and whether code precedes it on its line.
struct FmtComment {
    start: usize,
    text: String,
    /// `true` when only whitespace precedes the comment on its line.
    own_line: bool,
}

fn collect_comments(source: &SourceFile) -> Vec<FmtComment> {
    let text = source.content();
    avocet_lexer::lex(source)
        .comments
        .into_iter()
        .map(|span| {
            let line_start = text[..span.start].rfind('\n').map_or(0, |i| i + 1);
            FmtComment {
                start: span.start,
                text: text[span.start..span.end].to_string(),
                own_line: text[line_start..span.start].trim().is_empty(),
            }
        })
        .collect()
}

/// Formats a parsed Avocet AST `Program` into canonical, idempotent source text.
pub fn format_program(program: &Program) -> String {
    let mut f = Formatter::new();
    f.fmt_program(program);
    f.finish()
}

struct Formatter<'a> {
    out: String,
    indent: usize,
    source_text: &'a str,
    /// Comments still to be written, in source order (empty for [`format_program`]).
    comments: Vec<FmtComment>,
    next_comment: usize,
    last_comment_end: usize,
}

impl Formatter<'_> {
    fn new() -> Self {
        Self {
            out: String::new(),
            indent: 0,
            source_text: "",
            comments: Vec::new(),
            next_comment: 0,
            last_comment_end: 0,
        }
    }

    fn finish(mut self) -> String {
        while self.out.ends_with('\n') {
            self.out.pop();
        }
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        self.out
    }

    fn push(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn push_char(&mut self, c: char) {
        self.out.push(c);
    }

    fn newline(&mut self) {
        self.out.push('\n');
    }

    fn write_indent(&mut self) {
        for _ in 0..self.indent {
            self.out.push_str("    ");
        }
    }

    /// Writes every pending comment that starts before byte `pos` of the source. A comment
    /// that followed code on its line stays at the end of the line just written; the others
    /// get their own lines at the current indentation. Called at item, statement, field and
    /// arm boundaries, so a comment inside a multi-line expression moves to the next boundary
    /// but is never dropped.
    fn flush_comments_before(&mut self, pos: usize) {
        while let Some(c) = self.comments.get(self.next_comment) {
            if c.start >= pos {
                break;
            }
            let text = c.text.clone();
            let own_line = c.own_line;
            self.next_comment += 1;
            let trailing_newlines = self.out.len() - self.out.trim_end_matches('\n').len();
            // Formatting can collapse several source lines into one. Only attach a comment
            // if code has been written since the last comment, so a line comment cannot hide it.
            if !own_line && self.out.trim_end().len() > self.last_comment_end {
                self.out.truncate(self.out.len() - trailing_newlines);
                self.out.push(' ');
                self.out.push_str(&text);
                self.last_comment_end = self.out.len();
                for _ in 0..trailing_newlines.max(1) {
                    self.out.push('\n');
                }
            } else {
                if !self.out.is_empty() && trailing_newlines == 0 {
                    self.out.push('\n');
                }
                self.write_indent();
                self.out.push_str(&text);
                self.last_comment_end = self.out.len();
                self.out.push('\n');
            }
        }
    }

    fn fmt_program(&mut self, program: &Program) {
        let mut prev_was_use = false;
        for (i, item) in program.items.iter().enumerate() {
            let is_use = matches!(item, Item::Use(_));
            if i > 0 {
                self.newline();
                if !(prev_was_use && is_use) {
                    self.newline();
                }
            }
            self.flush_comments_before(item_start(item));
            self.fmt_item(item);
            prev_was_use = is_use;
        }
    }

    fn fmt_item(&mut self, item: &Item) {
        match item {
            Item::Use(u) => self.fmt_use(u),
            Item::Const(c) => self.fmt_const(c),
            Item::Struct(s) => self.fmt_struct(s),
            Item::Enum(e) => self.fmt_enum(e),
            Item::Trait(t) => self.fmt_trait(t),
            Item::Impl(imp) => self.fmt_impl(imp),
            Item::Fn(f) => self.fmt_fn(f),
            Item::ExternFn(f) => self.fmt_extern_fn(f),
            Item::Test(t) => self.fmt_test(t),
        }
    }

    fn fmt_extern_fn(&mut self, f: &ExternFnDecl) {
        self.write_indent();
        if f.is_pub {
            self.push("pub ");
        }
        self.push("extern ");
        if f.signature.is_async {
            self.push("async ");
        }
        self.push("fn ");
        self.push(&f.signature.name.name);
        self.fmt_generic_params(&f.signature.generic_params, &f.signature.generic_bounds);
        self.fmt_param_list(&f.signature.params);
        if let Some(ret) = &f.signature.return_type {
            self.push(" -> ");
            self.fmt_type(ret);
        }
        self.fmt_contracts(&f.signature.contracts);
    }

    fn fmt_use(&mut self, u: &UseDecl) {
        self.write_indent();
        self.push("use ");
        if let Some(foreign) = &u.foreign {
            self.push(foreign.lang.keyword());
            self.push_char(' ');
            self.fmt_escaped_string(&foreign.source);
        } else {
            self.fmt_path(&u.path);
        }
        if let Some(alias) = &u.alias {
            self.push(" as ");
            self.push(&alias.name);
        }
    }

    fn fmt_const(&mut self, c: &ConstDecl) {
        self.write_indent();
        if c.is_pub {
            self.push("pub ");
        }
        self.push("const ");
        self.push(&c.name.name);
        self.push(": ");
        self.fmt_type(&c.ty);
        self.push(" = ");
        self.fmt_expr(&c.value);
    }

    fn fmt_generic_params(&mut self, params: &[Ident], bounds: &[GenericBound]) {
        if params.is_empty() {
            return;
        }
        self.push_char('<');
        for (i, g) in params.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.push(&g.name);
            if let Some(b) = bounds.iter().find(|b| b.param.name == g.name)
                && !b.traits.is_empty()
            {
                self.push(": ");
                for (j, tp) in b.traits.iter().enumerate() {
                    if j > 0 {
                        self.push(" + ");
                    }
                    self.fmt_path(tp);
                }
            }
        }
        self.push_char('>');
    }

    fn fmt_struct(&mut self, s: &StructDecl) {
        self.write_indent();
        if s.is_pub {
            self.push("pub ");
        }
        self.push("struct ");
        self.push(&s.name.name);
        self.fmt_generic_params(&s.generic_params, &s.generic_bounds);
        if s.fields.is_empty() && s.invariants.is_empty() {
            self.push(" {}");
            return;
        }
        self.push(" {\n");
        self.indent += 1;
        for f in &s.fields {
            self.flush_comments_before(f.span.start);
            self.write_indent();
            self.fmt_struct_field(f);
            self.newline();
        }
        for inv in &s.invariants {
            self.flush_comments_before(inv.span.start);
            self.write_indent();
            self.push("invariant ");
            self.fmt_expr(&inv.condition);
            self.newline();
        }
        self.flush_comments_before(s.span.end);
        self.indent -= 1;
        self.write_indent();
        self.push_char('}');
    }

    fn fmt_struct_field(&mut self, f: &StructField) {
        if f.is_pub {
            self.push("pub ");
        }
        self.push(&f.name.name);
        self.push(": ");
        self.fmt_type(&f.ty);
        if let Some(def) = &f.default {
            self.push(" = ");
            self.fmt_expr(def);
        }
    }

    fn fmt_enum(&mut self, e: &EnumDecl) {
        self.write_indent();
        if e.is_pub {
            self.push("pub ");
        }
        self.push("enum ");
        self.push(&e.name.name);
        self.fmt_generic_params(&e.generic_params, &e.generic_bounds);
        if e.variants.is_empty() {
            self.push(" {}");
            return;
        }
        self.push(" {\n");
        self.indent += 1;
        for v in &e.variants {
            self.flush_comments_before(v.span.start);
            self.write_indent();
            self.fmt_enum_variant(v);
            self.newline();
        }
        self.flush_comments_before(e.span.end);
        self.indent -= 1;
        self.write_indent();
        self.push_char('}');
    }

    fn fmt_enum_variant(&mut self, v: &EnumVariant) {
        self.push(&v.name.name);
        match &v.kind {
            EnumVariantKind::Unit => {}
            EnumVariantKind::Tuple(tys) => {
                self.push_char('(');
                for (i, t) in tys.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_type(t);
                }
                self.push_char(')');
            }
            EnumVariantKind::Struct(fields) => {
                if fields.is_empty() {
                    self.push(" {}");
                } else {
                    self.push(" { ");
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_struct_field(f);
                    }
                    self.push(" }");
                }
            }
        }
    }

    fn fmt_trait(&mut self, t: &TraitDecl) {
        self.write_indent();
        if t.is_pub {
            self.push("pub ");
        }
        self.push("trait ");
        self.push(&t.name.name);
        self.fmt_generic_params(&t.generic_params, &t.generic_bounds);
        if t.methods.is_empty() {
            self.push(" {}");
            return;
        }
        self.push(" {\n");
        self.indent += 1;
        for m in &t.methods {
            self.flush_comments_before(m.span.start);
            self.fmt_fn_signature(m);
            self.newline();
        }
        self.flush_comments_before(t.span.end);
        self.indent -= 1;
        self.write_indent();
        self.push_char('}');
    }

    fn fmt_fn_signature(&mut self, m: &FnSignature) {
        self.write_indent();
        if m.is_async {
            self.push("async ");
        }
        self.push("fn ");
        self.push(&m.name.name);
        self.fmt_generic_params(&m.generic_params, &m.generic_bounds);
        self.fmt_param_list(&m.params);
        if let Some(ret) = &m.return_type {
            self.push(" -> ");
            self.fmt_type(ret);
        }
        self.fmt_contracts(&m.contracts);
    }

    fn fmt_impl(&mut self, imp: &ImplDecl) {
        self.write_indent();
        self.push("impl");
        self.fmt_generic_params(&imp.generic_params, &imp.generic_bounds);
        self.push_char(' ');
        if let Some(tpath) = &imp.trait_path {
            self.fmt_path(tpath);
            if !imp.trait_generic_args.is_empty() {
                self.push_char('<');
                for (i, a) in imp.trait_generic_args.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_type(a);
                }
                self.push_char('>');
            }
            self.push(" for ");
        }
        self.fmt_type(&imp.target_type);
        if imp.methods.is_empty() {
            self.push(" {}");
            return;
        }
        self.push(" {\n");
        self.indent += 1;
        for (i, m) in imp.methods.iter().enumerate() {
            if i > 0 {
                self.newline();
            }
            self.flush_comments_before(m.span.start);
            self.fmt_fn(m);
            self.newline();
        }
        self.flush_comments_before(imp.span.end);
        self.indent -= 1;
        self.write_indent();
        self.push_char('}');
    }

    fn fmt_fn(&mut self, f: &FnDecl) {
        self.write_indent();
        if f.is_pub {
            self.push("pub ");
        }
        if f.is_async {
            self.push("async ");
        }
        self.push("fn ");
        self.push(&f.name.name);
        self.fmt_generic_params(&f.generic_params, &f.generic_bounds);
        self.fmt_param_list(&f.params);
        if let Some(ret) = &f.return_type {
            self.push(" -> ");
            self.fmt_type(ret);
        }
        if f.contracts.is_empty() {
            self.push_char(' ');
            self.fmt_block(&f.body);
        } else {
            self.fmt_contracts(&f.contracts);
            self.newline();
            self.write_indent();
            self.fmt_block(&f.body);
        }
    }

    fn fmt_param_list(&mut self, params: &[Param]) {
        self.push_char('(');
        for (i, p) in params.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.fmt_param(p);
        }
        self.push_char(')');
    }

    fn fmt_param(&mut self, p: &Param) {
        if p.is_self && matches!(p.ty.kind, TypeKind::SelfType) {
            if p.is_mut {
                self.push("mut self");
            } else {
                self.push("self");
            }
            return;
        }
        self.push(&p.name.name);
        self.push(": ");
        if p.is_mut {
            self.push("mut ");
        }
        self.fmt_type(&p.ty);
        if let Some(def) = &p.default {
            self.push(" = ");
            self.fmt_expr(def);
        }
    }

    fn fmt_contracts(&mut self, contracts: &[ContractClause]) {
        for c in contracts {
            self.newline();
            self.indent += 1;
            self.write_indent();
            match c.kind {
                ContractKind::Requires => self.push("requires "),
                ContractKind::Ensures => self.push("ensures "),
            }
            self.fmt_expr(&c.condition);
            self.indent -= 1;
        }
    }

    fn fmt_test(&mut self, t: &TestDecl) {
        self.write_indent();
        self.push("test ");
        self.fmt_escaped_string(&t.name);
        self.push_char(' ');
        self.fmt_block(&t.body);
    }

    fn fmt_path(&mut self, path: &Path) {
        for (i, seg) in path.segments.iter().enumerate() {
            if i > 0 {
                self.push_char('.');
            }
            self.push(&seg.name);
        }
    }

    fn fmt_type(&mut self, ty: &TypeExpr) {
        match &ty.kind {
            TypeKind::Named { path, generic_args } => {
                self.fmt_path(path);
                if !generic_args.is_empty() {
                    self.push_char('<');
                    for (i, a) in generic_args.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_type(a);
                    }
                    self.push_char('>');
                }
            }
            TypeKind::SelfType => self.push("Self"),
            TypeKind::List(inner) => {
                self.push_char('[');
                self.fmt_type(inner);
                self.push_char(']');
            }
            TypeKind::Map { key, value } => {
                self.push_char('{');
                self.fmt_type(key);
                self.push(": ");
                self.fmt_type(value);
                self.push_char('}');
            }
            TypeKind::Tuple(elems) => {
                self.push_char('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_type(e);
                }
                self.push_char(')');
            }
            TypeKind::Optional(inner) => {
                self.fmt_type(inner);
                self.push_char('?');
            }
            TypeKind::Fn {
                params,
                return_type,
            } => {
                self.push("fn(");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_type(p);
                }
                self.push_char(')');
                if let Some(ret) = return_type {
                    self.push(" -> ");
                    self.fmt_type(ret);
                }
            }
            TypeKind::Error => self.push("<error>"),
        }
    }

    fn fmt_block(&mut self, block: &Block) {
        if block.stmts.is_empty() && block.tail_expr.is_none() {
            self.push("{}");
            return;
        }
        self.push("{\n");
        self.indent += 1;
        for stmt in &block.stmts {
            self.flush_comments_before(stmt_start(stmt));
            self.fmt_stmt(stmt);
            self.newline();
        }
        if let Some(tail) = &block.tail_expr {
            self.flush_comments_before(tail.span.start);
            self.write_indent();
            self.fmt_expr(tail);
            self.newline();
        }
        self.flush_comments_before(block.span.end);
        self.indent -= 1;
        self.write_indent();
        self.push_char('}');
    }

    fn fmt_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Let(l) => self.fmt_let_stmt(l),
            Stmt::Const(c) => self.fmt_const(c),
            Stmt::Return(r) => self.fmt_return_stmt(r),
            Stmt::Assert(a) => self.fmt_assert_stmt(a),
            Stmt::While(w) => self.fmt_while_stmt(w),
            Stmt::For(f) => self.fmt_for_stmt(f),
            Stmt::Defer(d) => self.fmt_defer_stmt(d),
            Stmt::Assign(a) => self.fmt_assign_stmt(a),
            Stmt::Expr(e) => {
                self.write_indent();
                self.fmt_expr(e);
            }
        }
    }

    fn fmt_let_stmt(&mut self, l: &LetStmt) {
        self.write_indent();
        self.push("let ");
        if l.is_mut {
            self.push("mut ");
        }
        match &l.pattern {
            Some(pattern) => self.fmt_pattern(pattern),
            None => self.push(&l.name.name),
        }
        if let Some(ty) = &l.ty {
            self.push(": ");
            self.fmt_type(ty);
        }
        self.push(" = ");
        self.fmt_expr(&l.value);
    }

    fn fmt_return_stmt(&mut self, r: &ReturnStmt) {
        self.write_indent();
        self.push("return");
        if let Some(val) = &r.value {
            self.push_char(' ');
            self.fmt_expr(val);
        }
    }

    fn fmt_assert_stmt(&mut self, a: &AssertStmt) {
        self.write_indent();
        self.push("assert ");
        self.fmt_expr(&a.condition);
        if let Some(msg) = &a.message {
            self.push(", ");
            self.fmt_expr(msg);
        }
    }

    fn fmt_while_stmt(&mut self, w: &WhileStmt) {
        self.write_indent();
        self.push("while ");
        self.fmt_expr(&w.condition);
        self.push_char(' ');
        self.fmt_block(&w.body);
    }

    fn fmt_for_stmt(&mut self, f: &ForStmt) {
        self.write_indent();
        self.push("for ");
        self.fmt_pattern(&f.pattern);
        self.push(" in ");
        self.fmt_expr(&f.iterable);
        self.push_char(' ');
        self.fmt_block(&f.body);
    }

    fn fmt_defer_stmt(&mut self, d: &DeferStmt) {
        self.write_indent();
        self.push("defer ");
        self.fmt_expr(&d.body);
    }

    fn fmt_assign_stmt(&mut self, a: &AssignStmt) {
        self.write_indent();
        self.fmt_expr(&a.target);
        match a.op {
            AssignOp::Assign => self.push(" = "),
            AssignOp::AddAssign => self.push(" += "),
            AssignOp::SubAssign => self.push(" -= "),
            AssignOp::MulAssign => self.push(" *= "),
            AssignOp::DivAssign => self.push(" /= "),
        }
        self.fmt_expr(&a.value);
    }

    fn fmt_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::IntLit(v) | ExprKind::FloatLit(v) => self.push(v),
            ExprKind::StringLit(v) => self.fmt_escaped_string(v),
            ExprKind::StringInterp(parts) => {
                // Interpolations are parsed separately from the outer token stream. Keep the
                // original spelling when an interpolation can contain a comment.
                if parts.iter().any(|part| {
                    matches!(part, StringPart::Expr { span, .. } if self.source_text
                        .get(span.start..span.end)
                        .is_some_and(|text| text.contains("/*") || text.contains("//")))
                }) {
                    self.out
                        .push_str(&self.source_text[expr.span.start..expr.span.end]);
                } else {
                    self.fmt_string_interp(parts);
                }
            }
            ExprKind::BoolLit(b) => self.push(if *b { "true" } else { "false" }),
            ExprKind::NoneLit => self.push("none"),
            ExprKind::Ident(id) => self.push(&id.name),
            ExprKind::ListLit(elems) => {
                self.push_char('[');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_expr(e);
                }
                self.push_char(']');
            }
            ExprKind::MapLit(entries) => {
                if entries.is_empty() {
                    self.push("{:}");
                } else {
                    self.push_char('{');
                    for (i, e) in entries.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_map_entry(e);
                    }
                    self.push_char('}');
                }
            }
            ExprKind::TupleLit(elems) => {
                self.push_char('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_expr(e);
                }
                if elems.len() == 1 {
                    self.push_char(',');
                }
                self.push_char(')');
            }
            ExprKind::StructLit {
                path,
                generic_args,
                fields,
            } => {
                self.fmt_path(path);
                if !generic_args.is_empty() {
                    self.push_char('<');
                    for (i, g) in generic_args.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_type(g);
                    }
                    self.push_char('>');
                }
                if fields.is_empty() {
                    self.push(" {}");
                } else {
                    self.push(" { ");
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.push(&f.name.name);
                        self.push(": ");
                        self.fmt_expr(&f.value);
                    }
                    self.push(" }");
                }
            }
            ExprKind::Lambda { params, body } => self.fmt_lambda(params, body),
            ExprKind::Match { scrutinee, arms } => {
                self.fmt_match(scrutinee, arms, expr.span.end);
            }
            ExprKind::Unary { op, operand } => {
                match op {
                    UnaryOp::Not => self.push("not "),
                    UnaryOp::Neg => self.push_char('-'),
                    UnaryOp::Await => self.push("await "),
                }
                let need_parens = expr_prec(operand) < 80;
                if need_parens {
                    self.push_char('(');
                }
                self.fmt_expr(operand);
                if need_parens {
                    self.push_char(')');
                }
            }
            ExprKind::Binary { op, left, right } => {
                let p = binary_prec(*op);
                let left_parens = expr_prec(left) < p;
                if left_parens {
                    self.push_char('(');
                }
                self.fmt_expr(left);
                if left_parens {
                    self.push_char(')');
                }

                self.push_char(' ');
                self.push(binary_op_str(*op));
                self.push_char(' ');

                let right_parens = expr_prec(right) <= p;
                if right_parens {
                    self.push_char('(');
                }
                self.fmt_expr(right);
                if right_parens {
                    self.push_char(')');
                }
            }
            ExprKind::Call {
                callee,
                generic_args,
                args,
            } => {
                let need_parens = expr_prec(callee) < 90;
                if need_parens {
                    self.push_char('(');
                }
                self.fmt_expr(callee);
                if need_parens {
                    self.push_char(')');
                }
                if !generic_args.is_empty() {
                    self.push_char('<');
                    for (i, g) in generic_args.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_type(g);
                    }
                    self.push_char('>');
                }
                self.push_char('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_expr(a);
                }
                self.push_char(')');
            }
            ExprKind::Field { base, field } => {
                let need_parens = expr_prec(base) < 90;
                if need_parens {
                    self.push_char('(');
                }
                self.fmt_expr(base);
                if need_parens {
                    self.push_char(')');
                }
                self.push_char('.');
                self.push(&field.name);
            }
            ExprKind::Index { base, index } => {
                let need_parens = expr_prec(base) < 90;
                if need_parens {
                    self.push_char('(');
                }
                self.fmt_expr(base);
                if need_parens {
                    self.push_char(')');
                }
                self.push_char('[');
                self.fmt_expr(index);
                self.push_char(']');
            }
            ExprKind::Try(inner) => {
                let need_parens = expr_prec(inner) < 90;
                if need_parens {
                    self.push_char('(');
                }
                self.fmt_expr(inner);
                if need_parens {
                    self.push_char(')');
                }
                self.push_char('?');
            }
            ExprKind::Old { inner, .. } => {
                self.push("old(");
                self.fmt_expr(inner);
                self.push_char(')');
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.push("if ");
                self.fmt_expr(condition);
                self.push_char(' ');
                self.fmt_block(then_branch);
                if let Some(eb) = else_branch {
                    self.push(" else ");
                    match eb {
                        ElseBranch::Block(b) => self.fmt_block(b),
                        ElseBranch::If(e) => self.fmt_expr(e),
                    }
                }
            }
            ExprKind::Block(b) => self.fmt_block(b),
            ExprKind::AsyncBlock(b) => {
                self.push("async ");
                self.fmt_block(b);
            }
            ExprKind::FfiBlock(b) => {
                self.push("ffi ");
                self.fmt_block(b);
            }
            ExprKind::Return(value) => {
                self.push("return");
                if let Some(v) = value {
                    self.push_char(' ');
                    self.fmt_expr(v);
                }
            }
            ExprKind::Error => self.push("<error>"),
        }
    }

    fn fmt_map_entry(&mut self, e: &MapEntry) {
        self.fmt_expr(&e.key);
        self.push(": ");
        self.fmt_expr(&e.value);
    }

    fn fmt_lambda(&mut self, params: &[LambdaParam], body: &Expr) {
        if params.is_empty() {
            self.push("|| ");
        } else {
            self.push_char('|');
            for (i, p) in params.iter().enumerate() {
                if i > 0 {
                    self.push(", ");
                }
                self.push(&p.name.name);
                if let Some(ty) = &p.ty {
                    self.push(": ");
                    if p.is_mut {
                        self.push("mut ");
                    }
                    self.fmt_type(ty);
                }
            }
            self.push("| ");
        }
        self.fmt_expr(body);
    }

    fn fmt_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], end: usize) {
        self.push("match ");
        self.fmt_expr(scrutinee);
        if arms.is_empty() {
            self.push(" {}");
            return;
        }
        self.push(" {\n");
        self.indent += 1;
        for arm in arms {
            self.flush_comments_before(arm.span.start);
            self.write_indent();
            self.fmt_pattern(&arm.pattern);
            if let Some(guard) = &arm.guard {
                self.push(" if ");
                self.fmt_expr(guard);
            }
            self.push(" => ");
            self.fmt_expr(&arm.body);
            self.newline();
        }
        self.flush_comments_before(end);
        self.indent -= 1;
        self.write_indent();
        self.push_char('}');
    }

    fn fmt_pattern(&mut self, pat: &Pattern) {
        match &pat.kind {
            PatternKind::Wildcard => self.push_char('_'),
            PatternKind::IntLit(v) | PatternKind::FloatLit(v) => self.push(v),
            PatternKind::StringLit(v) => self.fmt_escaped_string(v),
            PatternKind::BoolLit(b) => self.push(if *b { "true" } else { "false" }),
            PatternKind::NoneLit => self.push("none"),
            PatternKind::Ident(id) => self.push(&id.name),
            PatternKind::Tuple(elems) => {
                self.push_char('(');
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.push(", ");
                    }
                    self.fmt_pattern(e);
                }
                self.push_char(')');
            }
            PatternKind::Variant { path, args } => {
                self.fmt_path(path);
                if !args.is_empty() {
                    self.push_char('(');
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_pattern(a);
                    }
                    self.push_char(')');
                }
            }
            PatternKind::Struct { path, fields } => {
                self.fmt_path(path);
                if fields.is_empty() {
                    self.push(" {}");
                } else {
                    self.push(" { ");
                    for (i, f) in fields.iter().enumerate() {
                        if i > 0 {
                            self.push(", ");
                        }
                        self.fmt_field_pattern(f);
                    }
                    self.push(" }");
                }
            }
            PatternKind::Error => self.push("<error>"),
        }
    }

    fn fmt_field_pattern(&mut self, f: &FieldPattern) {
        self.push(&f.name.name);
        if let Some(pat) = &f.pattern {
            self.push(": ");
            self.fmt_pattern(pat);
        }
    }

    fn fmt_escaped_string(&mut self, s: &str) {
        self.push_char('"');
        self.push_escaped_str_body(s);
        self.push_char('"');
    }

    fn push_escaped_str_body(&mut self, s: &str) {
        for ch in s.chars() {
            match ch {
                '\\' => self.push("\\\\"),
                '"' => self.push("\\\""),
                '\n' => self.push("\\n"),
                '\r' => self.push("\\r"),
                '\t' => self.push("\\t"),
                '\0' => self.push("\\0"),
                '{' => self.push("{{"),
                '}' => self.push("}}"),
                // Other control characters have no visible form; `\u{...}` is canonical.
                other if other.is_control() => self.push(&format!("\\u{{{:X}}}", u32::from(other))),
                other => self.push_char(other),
            }
        }
    }

    fn fmt_string_interp(&mut self, parts: &[StringPart]) {
        self.push_char('"');
        for part in parts {
            match part {
                StringPart::Literal(lit) => self.push_escaped_str_body(lit),
                StringPart::Expr {
                    expr, format_spec, ..
                } => {
                    self.push_char('{');
                    self.fmt_expr(expr);
                    if let Some(spec) = format_spec {
                        self.push_char(':');
                        self.push(spec);
                    }
                    self.push_char('}');
                }
            }
        }
        self.push_char('"');
    }
}

/// Source offset where `item` begins (its first token).
const fn item_start(item: &Item) -> usize {
    match item {
        Item::Use(u) => u.span.start,
        Item::Const(c) => c.span.start,
        Item::Struct(s) => s.span.start,
        Item::Enum(e) => e.span.start,
        Item::Trait(t) => t.span.start,
        Item::Impl(i) => i.span.start,
        Item::Fn(f) => f.span.start,
        Item::ExternFn(f) => f.span.start,
        Item::Test(t) => t.span.start,
    }
}

/// Source offset where `stmt` begins (its first token).
const fn stmt_start(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Let(s) => s.span.start,
        Stmt::Const(s) => s.span.start,
        Stmt::Return(s) => s.span.start,
        Stmt::Assert(s) => s.span.start,
        Stmt::While(s) => s.span.start,
        Stmt::For(s) => s.span.start,
        Stmt::Defer(s) => s.span.start,
        Stmt::Assign(s) => s.span.start,
        Stmt::Expr(e) => e.span.start,
    }
}

const fn binary_prec(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Coalesce => 10,
        BinaryOp::Or => 20,
        BinaryOp::And => 30,
        BinaryOp::Eq | BinaryOp::Ne => 40,
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => 50,
        BinaryOp::Add | BinaryOp::Sub => 60,
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => 70,
    }
}

const fn binary_op_str(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Coalesce => "??",
        BinaryOp::Or => "or",
        BinaryOp::And => "and",
        BinaryOp::Eq => "==",
        BinaryOp::Ne => "!=",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
    }
}

const fn expr_prec(expr: &Expr) -> u8 {
    match &expr.kind {
        ExprKind::Binary { op, .. } => binary_prec(*op),
        ExprKind::Lambda { .. } => 5,
        ExprKind::Unary { .. } => 80,
        ExprKind::Call { .. }
        | ExprKind::Field { .. }
        | ExprKind::Index { .. }
        | ExprKind::Try(_) => 90,
        _ => 100,
    }
}
