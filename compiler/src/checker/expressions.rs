//! Checking expressions and converting between types.

use super::calls::Path;
use super::{Checked, Checker, PRELUDE};
use crate::ast::{self, BinaryOp, ExprKind, InterpolationPart, UnaryOp};
use crate::diagnostics::{closest_name, Diagnostic, Span};
use crate::ir;
use crate::types::{Bindings, Type};
use std::rc::Rc;

/// What the surrounding code does with an expression.
#[derive(Clone, Copy)]
pub(super) enum Want<'a> {
    /// The value is thrown away.
    Nothing,
    /// The value is used. The type is a hint: it helps with things like empty
    /// arrays, and the caller still converts the result.
    Value(Option<&'a Type>),
}

impl Checker {
    /// Checks an expression and converts it to the given type.
    pub(super) fn expr_as(&mut self, expr: &ast::Expr, ty: &Type) -> Checked<ir::Expr> {
        let value = self.expr(expr, Some(ty))?;
        self.convert(value, ty, expr.span)
    }

    pub(super) fn expr(&mut self, expr: &ast::Expr, hint: Option<&Type>) -> Checked<ir::Expr> {
        self.expr_wanting(expr, Want::Value(hint))
    }

    pub(super) fn expr_wanting(&mut self, expr: &ast::Expr, want: Want) -> Checked<ir::Expr> {
        let span = expr.span;
        let hint = match want {
            Want::Value(Some(Type::Param(_))) | Want::Nothing => None,
            Want::Value(hint) => hint,
        };
        let simple = |kind, ty| Ok(ir::Expr::new(kind, ty));
        match &expr.kind {
            ExprKind::Int(value) => simple(ir::ExprKind::Int(*value), Type::Int),
            ExprKind::Float(value) => simple(ir::ExprKind::Float(*value), Type::Float),
            ExprKind::Bool(value) => simple(ir::ExprKind::Bool(*value), Type::Bool),
            ExprKind::None => simple(ir::ExprKind::None, Type::None),
            ExprKind::Str(parts) => self.interpolation(parts),
            ExprKind::Name(name, arguments) => self.name(name, arguments, hint, span),
            ExprKind::Array(items) => self.array(items, hint, span),
            ExprKind::Map(entries) => self.map(entries, hint, span),
            ExprKind::Struct { ty, fields } => self.struct_literal(ty, fields, hint, span),
            ExprKind::Field(object, name, arguments) => {
                self.field(object, name, arguments, hint)
            }
            ExprKind::Index(object, index) => self.index(object, index, span),
            ExprKind::Call(callee, arguments) => self.call(callee, arguments, hint, span),
            ExprKind::Unary(operator, operand) => self.unary(*operator, operand, hint),
            ExprKind::Binary(operator, left, right) => {
                self.binary(*operator, left, right, hint, span)
            }
            ExprKind::Range { .. } => Err(Diagnostic::new(
                span,
                "a range can only be used in a `for` loop or to slice",
            )
            .help("like `for i in 0..10` or `items[0..3]`")),
            ExprKind::Try(inner) => self.try_expr(inner, hint, span),
            ExprKind::If {
                condition,
                then_block,
                else_block,
            } => self.if_expr(condition, then_block, else_block.as_ref(), want, span),
            ExprKind::Match { subject, arms } => self.match_expr(subject, arms, want, span),
            ExprKind::Closure { params, body } => self.closure(params, body, hint, span),
            ExprKind::Block(block) => self.block_expr(block, want),
        }
    }

    // ----- Conversions -----

    pub(super) fn convert(&mut self, value: ir::Expr, ty: &Type, span: Span) -> Checked<ir::Expr> {
        if value.ty == *ty {
            return Ok(value);
        }
        let wrap = |kind| Ok(ir::Expr::new(kind, ty.clone()));
        match (&value.ty, ty) {
            (Type::Poison, _) | (_, Type::Poison) => return Err(Diagnostic::silent(span)),
            // Code that never finishes fits anywhere.
            (Type::Never, _) => {
                return Ok(ir::Expr::new(
                    ir::ExprKind::Block(vec![ir::Stmt::Expr(value)], Box::new(ir::Expr::void())),
                    ty.clone(),
                ))
            }
            (Type::None, Type::Optional(_)) => return wrap(ir::ExprKind::None),
            (Type::Error, Type::Result(_)) => return wrap(value.kind),
            (Type::Int, Type::Float) => {
                return match value.kind {
                    ir::ExprKind::Int(number) => wrap(ir::ExprKind::Float(number as f64)),
                    _ => wrap(ir::ExprKind::IntToFloat(Box::new(value))),
                }
            }
            (found, Type::Optional(inner)) if self.converts(found, inner) => {
                let value = self.convert(value, inner, span)?;
                return wrap(ir::ExprKind::Some(Box::new(value)));
            }
            (found, Type::Result(inner)) if self.converts(found, inner) => {
                let value = self.convert(value, inner, span)?;
                return wrap(ir::ExprKind::Ok(Box::new(value)));
            }
            _ => {}
        }

        let wanted = self.show(ty);
        let found = self.show(&value.ty);
        if value.ty == Type::Void {
            return Err(Diagnostic::new(
                span,
                format!("expected `{wanted}`, but this doesn't produce a value"),
            ));
        }
        let diagnostic = Diagnostic::new(span, format!("expected `{wanted}`, found `{found}`"));
        let help = match (&value.ty, ty) {
            (Type::Optional(inner), _) if self.converts(inner, ty) => {
                "it might be `none`; use `??`, `if let` or `match` to handle that"
            }
            (Type::Result(inner), _) if self.converts(inner, ty) => {
                "it might have failed; use `try`, `??` or `match` to handle that"
            }
            (Type::Float, Type::Int) => "use `int(...)` to drop the decimals",
            (Type::String, Type::Int) => "use `.to_int()` to read a number from text",
            (Type::String, Type::Float) => "use `.to_float()` to read a number from text",
            (_, Type::String) => "put it in a string with `\"{...}\"`",
            (Type::None, _) => "only optional types like `int?` can be `none`",
            (Type::Error, _) => "a function that can fail returns a type like `int!`",
            _ => return Err(diagnostic),
        };
        Err(diagnostic.help(help))
    }

    /// Whether `convert` would succeed.
    fn converts(&self, from: &Type, to: &Type) -> bool {
        if from == to {
            return true;
        }
        match (from, to) {
            (Type::Never, _) | (Type::Int, Type::Float) => true,
            (Type::None, Type::Optional(_)) | (Type::Error, Type::Result(_)) => true,
            (_, Type::Optional(inner) | Type::Result(inner)) => self.converts(from, inner),
            _ => false,
        }
    }

    /// The type that two branches or operands have in common.
    fn common_type(&self, left: &Type, right: &Type) -> Option<Type> {
        if self.converts(right, left) {
            return Some(left.clone());
        }
        if self.converts(left, right) {
            return Some(right.clone());
        }
        match (left, right) {
            (Type::None, other) | (other, Type::None) if other.is_complete() => {
                Some(Type::optional(other.clone()))
            }
            (Type::Error, other) | (other, Type::Error) if other.is_complete() => {
                Some(Type::result(other.clone()))
            }
            (Type::Optional(inner), other) | (other, Type::Optional(inner)) => {
                Some(Type::optional(self.common_type(inner, other)?))
            }
            _ => None,
        }
    }

    // ----- Blocks and branches -----

    pub(super) fn block_expr(&mut self, block: &ast::Block, want: Want) -> Checked<ir::Expr> {
        let ends = |finishes| if finishes { Type::Void } else { Type::Never };
        self.scoped(|checker| {
            if let (Want::Value(hint), Some((last, before))) = (want, block.statements.split_last())
            {
                if let ast::StmtKind::Expr(last) = &last.kind {
                    let (statements, finishes) = checker.statements(before);
                    let value = checker.expr(last, hint)?;
                    let ty = if finishes {
                        value.ty.clone()
                    } else {
                        Type::Never
                    };
                    return Ok(ir::Expr::new(
                        ir::ExprKind::Block(statements, Box::new(value)),
                        ty,
                    ));
                }
            }
            let (statements, finishes) = checker.statements(&block.statements);
            Ok(ir::Expr::new(
                ir::ExprKind::Block(statements, Box::new(ir::Expr::void())),
                ends(finishes),
            ))
        })
    }

    /// Converts all branches to one type.
    pub(super) fn join_branches(
        &mut self,
        branches: Vec<(ir::Expr, Span)>,
        want: Want,
    ) -> Checked<(Vec<ir::Expr>, Type)> {
        let hint = match want {
            Want::Nothing => {
                let finishes = branches.iter().any(|(branch, _)| branch.ty != Type::Never);
                let ty = if finishes { Type::Void } else { Type::Never };
                let branches = branches.into_iter().map(|(branch, _)| branch).collect();
                return Ok((branches, ty));
            }
            Want::Value(hint) => hint,
        };
        let all_never = branches.iter().all(|(branch, _)| branch.ty == Type::Never);
        if all_never {
            let branches = branches.into_iter().map(|(branch, _)| branch).collect();
            return Ok((branches, Type::Never));
        }

        let target = match hint {
            Some(hint) if hint.is_complete() && *hint != Type::Void => hint.clone(),
            _ => {
                let mut target = Type::Never;
                for (branch, span) in &branches {
                    target = self.common_type(&target, &branch.ty).ok_or_else(|| {
                        Diagnostic::new(
                            *span,
                            format!(
                                "this is `{}`, but the other branches are `{}`",
                                self.show(&branch.ty),
                                self.show(&target)
                            ),
                        )
                    })?;
                }
                target
            }
        };
        let mut converted = Vec::new();
        for (branch, span) in branches {
            converted.push(self.convert(branch, &target, span)?);
        }
        Ok((converted, target))
    }

    fn if_expr(
        &mut self,
        condition: &ast::Condition,
        then_block: &ast::Block,
        else_block: Option<&ast::Block>,
        want: Want,
        span: Span,
    ) -> Checked<ir::Expr> {
        // Without an `else` there might be no value, so it is only a statement.
        let want = if else_block.is_some() { want } else { Want::Nothing };

        let (kind, ty) = match condition {
            ast::Condition::Bool(condition) => {
                let checked = self.expr_as(condition, &Type::Bool);
                let checked = self.recover(checked);
                let then_value = self.block_expr(then_block, want);
                let then_value = self.recover(then_value);
                let else_value = self.else_value(else_block, want);
                let else_value = self.recover(else_value);
                let (Some(checked), Some(then_value), Some(else_value)) =
                    (checked, then_value, else_value)
                else {
                    return Err(Diagnostic::silent(span));
                };
                let else_span = else_block.map_or(span, |block| block.span);
                let branches = vec![(then_value, then_block.span), (else_value, else_span)];
                let (mut branches, ty) = self.join_branches(branches, want)?;
                let else_value = Box::new(branches.pop().unwrap());
                let then_value = Box::new(branches.pop().unwrap());
                (
                    ir::ExprKind::If(Box::new(checked), then_value, else_value),
                    ty,
                )
            }
            ast::Condition::Let(name, subject) => {
                let subject_ir = self.expr(subject, None)?;
                let (pattern, then_value) = self.scoped(|checker| {
                    let pattern = checker.unwrapping_pattern(name, &subject_ir.ty, subject.span)?;
                    Ok((pattern, checker.block_expr(then_block, want)?))
                })?;
                let else_value = self.else_value(else_block, want)?;
                let else_span = else_block.map_or(span, |block| block.span);
                let branches = vec![(then_value, then_block.span), (else_value, else_span)];
                let (mut branches, ty) = self.join_branches(branches, want)?;
                let otherwise = ir::Arm {
                    pattern: ir::Pattern::Any,
                    guard: None,
                    body: branches.pop().unwrap(),
                };
                let matched = ir::Arm {
                    pattern,
                    guard: None,
                    body: branches.pop().unwrap(),
                };
                (
                    ir::ExprKind::Match(Box::new(subject_ir), vec![matched, otherwise]),
                    ty,
                )
            }
        };
        Ok(ir::Expr::new(kind, ty))
    }

    fn else_value(&mut self, block: Option<&ast::Block>, want: Want) -> Checked<ir::Expr> {
        match block {
            Some(block) => self.block_expr(block, want),
            None => Ok(ir::Expr::void()),
        }
    }

    // ----- Names and literals -----

    pub(super) fn find_global(&self, name: &str) -> Option<usize> {
        self.scopes[self.module()]
            .globals
            .get(name)
            .or_else(|| self.scopes[PRELUDE].globals.get(name))
            .copied()
    }

    pub(super) fn global(&mut self, id: usize, span: Span) -> Checked<ir::Expr> {
        match self.globals[id].ty.clone() {
            Some(Type::Poison) => Err(Diagnostic::silent(span)),
            Some(ty) => Ok(ir::Expr::new(ir::ExprKind::Global(id), ty)),
            None => Err(Diagnostic::new(
                span,
                format!(
                    "`{}` is used before it has a value",
                    self.globals[id].ast.name.text
                ),
            )
            .help("move its declaration up, before this one")),
        }
    }

    fn name(
        &mut self,
        name: &str,
        arguments: &[ast::TypeExpr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        if let Some(variable) = self.lookup(name) {
            let ty = self.context().locals[variable.local].ty.clone();
            if ty == Type::Poison {
                return Err(Diagnostic::silent(span));
            }
            return Ok(ir::Expr::new(ir::ExprKind::Local(variable.local), ty));
        }
        if let Some(id) = self.find_global(name) {
            return self.global(id, span);
        }
        if let Some(id) = self.find_function(self.module(), name) {
            return self.function_value(id, arguments, hint, span);
        }
        Err(self.unknown_name(name, span))
    }

    pub(super) fn unknown_name(&self, name: &str, span: Span) -> Diagnostic {
        let scope = &self.scopes[self.module()];
        if scope.types.contains_key(name) {
            return Diagnostic::new(span, format!("`{name}` is a type, not a value"));
        }
        if scope.modules.contains_key(name) {
            return Diagnostic::new(span, format!("`{name}` is a module, not a value"));
        }
        let familiar = match name {
            "null" | "undefined" | "nil" | "None" => Some("use `none` for a missing value"),
            "console" => Some("use `print(...)`"),
            "this" => Some("use `self`"),
            _ => None,
        };
        let diagnostic = Diagnostic::new(span, format!("there is nothing called `{name}` here"));
        if let Some(help) = familiar {
            return diagnostic.help(help);
        }
        if crate::is_standard_module(name) {
            return diagnostic.help(format!("add `import {name}` at the top of the file"));
        }

        const BUILTINS: [&str; 8] = ["print", "eprint", "panic", "assert", "error", "some", "ok", "str"];
        let variables = self
            .contexts
            .iter()
            .flat_map(|context| context.scopes.iter().flatten())
            .map(|variable| variable.name.as_str());
        let prelude = self.scopes[PRELUDE].functions.keys();
        let known = scope.functions.keys().chain(scope.globals.keys()).chain(prelude);
        let candidates = variables
            .chain(known.map(String::as_str))
            .chain(BUILTINS);
        match closest_name(name, candidates) {
            Some(suggestion) => diagnostic.help(format!("did you mean `{suggestion}`?")),
            None => diagnostic,
        }
    }

    fn interpolation(&mut self, parts: &[InterpolationPart]) -> Checked<ir::Expr> {
        if let [InterpolationPart::Text(text)] = parts {
            return Ok(ir::Expr::string(text.clone()));
        }
        let mut checked = Vec::new();
        for part in parts {
            checked.push(match part {
                InterpolationPart::Text(text) => ir::Expr::string(text.clone()),
                InterpolationPart::Code(expr) => self.printable(expr)?,
            });
        }
        Ok(ir::Expr::new(
            ir::ExprKind::Interpolate(checked),
            Type::String,
        ))
    }

    pub(super) fn printable(&mut self, expr: &ast::Expr) -> Checked<ir::Expr> {
        let value = self.expr(expr, None)?;
        match value.ty {
            Type::None => Ok(ir::Expr::string("none")),
            Type::Void => Err(Diagnostic::new(expr.span, "this doesn't produce a value")),
            Type::Error => self.convert(value, &Type::result(Type::Void), expr.span),
            _ => Ok(value),
        }
    }

    fn array(&mut self, items: &[ast::Expr], hint: Option<&Type>, span: Span) -> Checked<ir::Expr> {
        let hint = match unwrap_hint(hint) {
            Some(Type::Array(item)) if !matches!(**item, Type::Param(_)) => Some((**item).clone()),
            _ => None,
        };
        let mut checked = Vec::new();
        for item in items {
            checked.push((self.expr(item, hint.as_ref())?, item.span));
        }
        if items.is_empty() {
            return match hint {
                Some(item) if item.is_complete() => Ok(ir::Expr::new(
                    ir::ExprKind::Array(Vec::new()),
                    Type::array(item),
                )),
                _ => Err(Diagnostic::new(
                    span,
                    "it isn't clear what this empty array will hold",
                )
                .help("add a type, like `let items: [int] = []`")),
            };
        }
        let (items, ty) = self.join_items(checked, hint.as_ref())?;
        Ok(ir::Expr::new(ir::ExprKind::Array(items), Type::array(ty)))
    }

    fn join_items(
        &mut self,
        items: Vec<(ir::Expr, Span)>,
        hint: Option<&Type>,
    ) -> Checked<(Vec<ir::Expr>, Type)> {
        let mut ty = match hint {
            Some(hint) if hint.is_complete() => hint.clone(),
            _ => items[0].0.ty.clone(),
        };
        if !hint.is_some_and(Type::is_complete) {
            for (item, span) in &items[1..] {
                ty = self.common_type(&ty, &item.ty).ok_or_else(|| {
                    Diagnostic::new(
                        *span,
                        format!(
                            "this is `{}`, but the items before it are `{}`",
                            self.show(&item.ty),
                            self.show(&ty)
                        ),
                    )
                    .help("everything in an array or map has to have the same type")
                })?;
            }
            self.require_known_type(&ty, items[0].1)?;
        }
        let mut converted = Vec::new();
        for (item, span) in items {
            converted.push(self.convert(item, &ty, span)?);
        }
        Ok((converted, ty))
    }

    fn map(
        &mut self,
        entries: &[(ast::Expr, ast::Expr)],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let (key_hint, value_hint) = match unwrap_hint(hint) {
            Some(Type::Map(key, value)) => (Some((**key).clone()), Some((**value).clone())),
            _ => (None, None),
        };
        if entries.is_empty() {
            return match (key_hint, value_hint) {
                (Some(key), Some(value)) if key.is_complete() && value.is_complete() => {
                    Ok(ir::Expr::new(
                        ir::ExprKind::Map(Vec::new()),
                        Type::Map(Rc::new(key), Rc::new(value)),
                    ))
                }
                _ => Err(Diagnostic::new(
                    span,
                    "it isn't clear what this empty map will hold",
                )
                .help("add a type, like `let ages: {string: int} = {}`")),
            };
        }
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for (key, value) in entries {
            keys.push((self.expr(key, key_hint.as_ref())?, key.span));
            values.push((self.expr(value, value_hint.as_ref())?, value.span));
        }
        let (keys, key_type) = self.join_items(keys, key_hint.as_ref())?;
        let (values, value_type) = self.join_items(values, value_hint.as_ref())?;
        Ok(ir::Expr::new(
            ir::ExprKind::Map(keys.into_iter().zip(values).collect()),
            Type::Map(Rc::new(key_type), Rc::new(value_type)),
        ))
    }

    fn struct_literal(
        &mut self,
        ty: &ast::TypeExpr,
        fields: &[(ast::Name, ast::Expr)],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let ast::TypeExprKind::Named {
            module,
            name,
            arguments,
        } = &ty.kind
        else {
            unreachable!("the parser only makes named struct literals");
        };

        // `Box { value: 1 }` may leave out type arguments, so the name is
        // looked up without them.
        let mut base = ast::Expr {
            kind: ExprKind::Name(name.text.clone(), arguments.clone()),
            span: name.span,
        };
        if let Some(module) = module {
            let module = ast::Expr {
                kind: ExprKind::Name(module.text.clone(), Vec::new()),
                span: module.span,
            };
            base.kind = ExprKind::Field(Box::new(module), name.clone(), arguments.clone());
        }
        let Some(Path::Type(super::TypeName::Struct(id), arguments)) = self.path(&base) else {
            // Gives the usual message for types that don't exist.
            self.type_from_ast(ty)?;
            return Err(Diagnostic::new(
                ty.span,
                format!("`{}` isn't a struct", name.text),
            ));
        };

        let info = &self.types.structs[id];
        let type_params = info.type_params.clone();
        let declared = info.fields.clone();
        let struct_name = info.name.clone();

        // Match the written fields with the declared ones.
        let mut positions = Vec::new();
        for (index, (field, _)) in fields.iter().enumerate() {
            let position = declared.iter().position(|(known, _)| *known == field.text);
            let Some(position) = position else {
                let known = declared.iter().map(|(known, _)| known.as_str());
                let mut diagnostic = Diagnostic::new(
                    field.span,
                    format!("`{struct_name}` has no field called `{}`", field.text),
                );
                if let Some(suggestion) = closest_name(&field.text, known) {
                    diagnostic = diagnostic.help(format!("did you mean `{suggestion}`?"));
                }
                return Err(diagnostic);
            };
            if positions[..index].contains(&position) {
                return Err(Diagnostic::new(
                    field.span,
                    format!("`{}` is set twice", field.text),
                ));
            }
            positions.push(position);
        }

        let params: Vec<Type> = positions
            .iter()
            .map(|&position| declared[position].1.clone())
            .collect();
        let values: Vec<ast::Expr> = fields.iter().map(|(_, value)| value.clone()).collect();
        let all_params = type_params.iter().cloned().map(Type::Param).collect();
        let result = Type::Struct(id, all_params);
        let bindings = self.explicit_bindings(&type_params, &arguments, span)?;
        let (bindings, checked) = self.infer_arguments(
            &struct_name,
            &type_params,
            bindings,
            &params,
            &values,
            &result,
            hint,
            span,
        )?;

        let mut slots: Vec<Option<ir::Expr>> = declared.iter().map(|_| None).collect();
        for (position, value) in positions.into_iter().zip(checked) {
            slots[position] = Some(value);
        }
        let mut missing = Vec::new();
        for (index, slot) in slots.iter_mut().enumerate() {
            if slot.is_some() {
                continue;
            }
            let (module, structure) = self.struct_asts[id].clone();
            match &structure.fields[index].default {
                Some(default) => {
                    let ty = declared[index].1.substitute(&bindings);
                    let value = self.in_module(module, bindings.clone(), |checker| {
                        checker.expr_as(default, &ty)
                    })?;
                    *slot = Some(value);
                }
                None if matches!(declared[index].1, Type::Optional(_)) => {
                    let ty = declared[index].1.substitute(&bindings);
                    *slot = Some(ir::Expr::new(ir::ExprKind::None, ty));
                }
                None => missing.push(format!("`{}`", declared[index].0)),
            }
        }
        if !missing.is_empty() {
            return Err(Diagnostic::new(
                ty.span,
                format!("`{struct_name}` also needs {}", missing.join(" and ")),
            ));
        }
        Ok(ir::Expr::new(
            ir::ExprKind::Struct(slots.into_iter().flatten().collect()),
            result.substitute(&bindings),
        ))
    }

    /// Checks something written in another module, without letting it see the
    /// variables around the current code or around the closures it is in. The
    /// only type parameters it knows are the ones in `type_arguments`.
    fn in_module<T>(
        &mut self,
        module: usize,
        type_arguments: Bindings,
        action: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let hidden: Vec<_> = self
            .contexts
            .iter_mut()
            .map(|context| std::mem::replace(&mut context.scopes, vec![Vec::new()]))
            .collect();
        let previous = std::mem::replace(&mut self.context().module, module);
        let outer_arguments = std::mem::replace(&mut self.context().type_arguments, type_arguments);
        let result = action(self);
        for (context, scopes) in self.contexts.iter_mut().zip(hidden) {
            context.scopes = scopes;
        }
        self.context().module = previous;
        self.context().type_arguments = outer_arguments;
        result
    }

    // ----- Fields and indexing -----

    fn field(
        &mut self,
        object: &ast::Expr,
        name: &ast::Name,
        arguments: &[ast::TypeExpr],
        hint: Option<&Type>,
    ) -> Checked<ir::Expr> {
        if let Some(path) = self.path(object) {
            return self.path_value(path, name, arguments, hint);
        }
        let object_ir = self.expr(object, None)?;
        if let Type::Struct(id, arguments) = &object_ir.ty {
            let position = self.types.structs[*id]
                .fields
                .iter()
                .position(|(known, _)| *known == name.text);
            if let Some(position) = position {
                let ty = self.types.field_type(*id, arguments, position);
                if ty == Type::Poison {
                    return Err(Diagnostic::silent(name.span));
                }
                return Ok(ir::Expr::new(
                    ir::ExprKind::Field(Box::new(object_ir), position),
                    ty,
                ));
            }
        }
        Err(self.unknown_member(&object_ir.ty, name, false))
    }

    fn index(&mut self, object: &ast::Expr, index: &ast::Expr, span: Span) -> Checked<ir::Expr> {
        let object_ir = self.expr(object, None)?;
        if let ExprKind::Range {
            start,
            end,
            inclusive,
        } = &index.kind
        {
            let start = self.expr_as(start, &Type::Int)?;
            let mut end = self.expr_as(end, &Type::Int)?;
            if *inclusive {
                let one = ir::Expr::new(ir::ExprKind::Int(1), Type::Int);
                end = ir::Expr::new(
                    ir::ExprKind::Binary(BinaryOp::Add, Box::new(end), Box::new(one), span),
                    Type::Int,
                );
            }
            let runtime = match object_ir.ty {
                Type::Array(_) => "zolt_array_slice",
                Type::String => "zolt_string_slice",
                _ => {
                    let shown = self.show(&object_ir.ty);
                    return Err(Diagnostic::new(
                        object.span,
                        format!("can't take a slice of `{shown}`"),
                    ));
                }
            };
            let ty = object_ir.ty.clone();
            return Ok(ir::Expr::new(
                ir::ExprKind::CallRuntime(ir::RuntimeCall {
                    name: runtime.to_string(),
                    arguments: vec![object_ir, start, end],
                    params: vec![ty.clone(), Type::Int, Type::Int],
                    result: ty.clone(),
                }),
                ty,
            ));
        }
        match object_ir.ty.clone() {
            Type::Array(item) => {
                let index = self.expr_as(index, &Type::Int)?;
                Ok(ir::Expr::new(
                    ir::ExprKind::Index(Box::new(object_ir), Box::new(index), span),
                    (*item).clone(),
                ))
            }
            Type::Map(key, value) => {
                let key = self.expr_as(index, &key)?;
                Ok(ir::Expr::new(
                    ir::ExprKind::MapGet(Box::new(object_ir), Box::new(key)),
                    Type::Optional(value),
                ))
            }
            Type::String => Err(Diagnostic::new(span, "a string can't be indexed").help(
                "characters have different sizes; use `text.chars()[i]`, `text[a..b]` or `text.byte(i)`",
            )),
            ty => {
                let shown = self.show(&ty);
                let mut diagnostic =
                    Diagnostic::new(object.span, format!("can't index a value of type `{shown}`"));
                if let Type::Optional(_) = ty {
                    diagnostic = diagnostic.help("it might be `none`, so unwrap it first");
                }
                Err(diagnostic)
            }
        }
    }

    // ----- Operators -----

    fn unary(
        &mut self,
        operator: UnaryOp,
        operand: &ast::Expr,
        hint: Option<&Type>,
    ) -> Checked<ir::Expr> {
        let checked = match operator {
            UnaryOp::Not => self.expr_as(operand, &Type::Bool)?,
            UnaryOp::BitNot => self.expr_as(operand, &Type::Int)?,
            UnaryOp::Negate => self.expr(operand, hint)?,
        };
        if !matches!(checked.ty, Type::Int | Type::Float | Type::Bool)
            || (operator == UnaryOp::Negate && checked.ty == Type::Bool)
        {
            let shown = self.show(&checked.ty);
            return Err(Diagnostic::new(
                operand.span,
                format!("`-` doesn't work on `{shown}`"),
            ));
        }
        let ty = checked.ty.clone();
        Ok(ir::Expr::new(
            ir::ExprKind::Unary(operator, Box::new(checked)),
            ty,
        ))
    }

    pub(super) fn binary(
        &mut self,
        operator: BinaryOp,
        left: &ast::Expr,
        right: &ast::Expr,
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        use BinaryOp::*;
        let make = |left, right, ty| {
            Ok(ir::Expr::new(
                ir::ExprKind::Binary(operator, Box::new(left), Box::new(right), span),
                ty,
            ))
        };
        match operator {
            Default => return self.default_expr(left, right, hint),
            And | Or => {
                let left = self.expr_as(left, &Type::Bool)?;
                let right = self.expr_as(right, &Type::Bool)?;
                return make(left, right, Type::Bool);
            }
            Equal | NotEqual => {
                let left_ir = self.expr(left, None)?;
                let left_hint = left_ir.ty.is_complete().then(|| left_ir.ty.clone());
                let right_ir = self.expr(right, left_hint.as_ref())?;
                let Some(ty) = self.common_type(&left_ir.ty, &right_ir.ty) else {
                    let message = format!(
                        "`{}` and `{}` can't be compared",
                        self.show(&left_ir.ty),
                        self.show(&right_ir.ty)
                    );
                    return Err(Diagnostic::new(span, message));
                };
                self.require_known_type(&ty, span)?;
                let left_ir = self.convert(left_ir, &ty, left.span)?;
                let right_ir = self.convert(right_ir, &ty, right.span)?;
                let equal = ir::Expr::new(
                    ir::ExprKind::Equal(Box::new(left_ir), Box::new(right_ir)),
                    Type::Bool,
                );
                return Ok(match operator {
                    Equal => equal,
                    _ => ir::Expr::new(
                        ir::ExprKind::Unary(UnaryOp::Not, Box::new(equal)),
                        Type::Bool,
                    ),
                });
            }
            _ => {}
        }

        let left_ir = self.expr(left, None)?;
        let right_ir = self.expr(right, None)?;
        let mismatch = |checker: &Checker, help: Option<&str>| {
            let message = format!(
                "`{}` doesn't work on `{}` and `{}`",
                operator.symbol(),
                checker.show(&left_ir.ty),
                checker.show(&right_ir.ty)
            );
            let diagnostic = Diagnostic::new(span, message);
            Err(match help {
                Some(help) => diagnostic.help(help),
                None => diagnostic,
            })
        };
        if left_ir.ty == Type::Poison || right_ir.ty == Type::Poison {
            return Err(Diagnostic::silent(span));
        }

        let ty = match (&left_ir.ty, &right_ir.ty) {
            (Type::Int, Type::Int) => Type::Int,
            (Type::Int | Type::Float, Type::Int | Type::Float) => Type::Float,
            (Type::String, Type::String) => Type::String,
            (Type::Optional(_), _) | (_, Type::Optional(_)) => {
                return mismatch(self, Some("one side might be `none`; handle that with `??`"));
            }
            (Type::Result(_), _) | (_, Type::Result(_)) => {
                return mismatch(self, Some("one side might have failed; use `try` or `??`"));
            }
            (Type::String, _) | (_, Type::String) if operator == Add => {
                return mismatch(self, Some("build the text with `\"{a}{b}\"` instead"));
            }
            _ => return mismatch(self, None),
        };
        let result = match operator {
            Add => ty.clone(),
            Sub | Mul | Div | Rem if ty != Type::String => ty.clone(),
            BitAnd | BitOr | BitXor | ShiftLeft | ShiftRight if ty == Type::Int => Type::Int,
            Less | LessEqual | Greater | GreaterEqual => Type::Bool,
            _ => return mismatch(self, None),
        };
        let left_ir = self.convert(left_ir, &ty, left.span)?;
        let right_ir = self.convert(right_ir, &ty, right.span)?;
        make(left_ir, right_ir, result)
    }

    /// `value ?? fallback`
    fn default_expr(
        &mut self,
        left: &ast::Expr,
        right: &ast::Expr,
        hint: Option<&Type>,
    ) -> Checked<ir::Expr> {
        let left_ir = self.expr(left, hint)?;
        let (Type::Optional(inner) | Type::Result(inner)) = left_ir.ty.clone() else {
            let shown = self.show(&left_ir.ty);
            return Err(Diagnostic::new(
                left.span,
                format!("this is `{shown}`, which always has a value"),
            )
            .help("`??` is for optionals like `int?` and results like `int!`"));
        };
        let right_ir = self.expr(right, Some(&inner))?;
        // The fallback can be optional too, as in `first ?? second ?? 0`.
        let ty = if self.converts(&right_ir.ty, &inner) {
            (*inner).clone()
        } else {
            match self.common_type(&inner, &right_ir.ty) {
                Some(ty) => ty,
                None => (*inner).clone(),
            }
        };
        let right_ir = self.convert(right_ir, &ty, right.span)?;
        let kind = if ty == *inner {
            ir::ExprKind::Default(Box::new(left_ir), Box::new(right_ir))
        } else {
            let local = self.new_local((*inner).clone());
            let bind = Box::new(ir::Pattern::Bind(local));
            let pattern = match left_ir.ty {
                Type::Optional(_) => ir::Pattern::Some(bind),
                _ => ir::Pattern::Ok(bind),
            };
            let value = ir::Expr::new(ir::ExprKind::Local(local), (*inner).clone());
            let present = ir::Arm {
                pattern,
                guard: None,
                body: self.convert(value, &ty, left.span)?,
            };
            let absent = ir::Arm {
                pattern: ir::Pattern::Any,
                guard: None,
                body: right_ir,
            };
            ir::ExprKind::Match(Box::new(left_ir), vec![present, absent])
        };
        Ok(ir::Expr::new(kind, ty))
    }

    fn try_expr(
        &mut self,
        inner: &ast::Expr,
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let value = self.expr(inner, hint)?;
        let result = self.context().result.clone();
        let ty = match (&value.ty, &result) {
            (Type::Result(ty), Some(Type::Result(_)))
            | (Type::Optional(ty), Some(Type::Optional(_))) => (**ty).clone(),
            (Type::Result(_) | Type::Optional(_), None) => {
                return Err(Diagnostic::new(
                    span,
                    "`try` can't be used in a function whose return type isn't written down",
                )
                .help("use `match` here, or move this code to a named function"))
            }
            (Type::Result(_), _) => {
                return Err(Diagnostic::new(
                    span,
                    "`try` passes errors on, but this function can't return one",
                )
                .help("make its return type end in `!`, like `-> int!` or `-> void!`"))
            }
            (Type::Optional(_), _) => {
                return Err(Diagnostic::new(
                    span,
                    "`try` passes `none` on, but this function doesn't return an optional",
                )
                .help("use `??` to supply a fallback"))
            }
            (ty, _) => {
                let shown = self.show(ty);
                return Err(Diagnostic::new(
                    inner.span,
                    format!("this is `{shown}`, which can't fail, so `try` isn't needed"),
                ));
            }
        };
        Ok(ir::Expr::new(ir::ExprKind::Try(Box::new(value)), ty))
    }

    // ----- Closures -----

    pub(super) fn closure(
        &mut self,
        params: &[ast::Param],
        body: &ast::ClosureBody,
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let (param_hints, result_hint) = match unwrap_hint(hint) {
            Some(Type::Function(params, result)) => (params.to_vec(), Some((**result).clone())),
            _ => (Vec::new(), None),
        };
        if hint.is_some() && !param_hints.is_empty() && param_hints.len() != params.len() {
            return Err(Diagnostic::new(
                span,
                format!(
                    "this function should take {} parameters, but it has {}",
                    param_hints.len(),
                    params.len()
                ),
            ));
        }
        let mut param_types = Vec::new();
        for (index, param) in params.iter().enumerate() {
            let ty = match (&param.ty, param_hints.get(index)) {
                (Some(ty), _) => self.type_from_ast(ty)?,
                (None, Some(hint)) if hint.is_complete() => hint.clone(),
                _ => {
                    return Err(Diagnostic::new(
                        param.name.span,
                        format!("it isn't clear what type `{}` has", param.name.text),
                    )
                    .help(format!("add a type, like `({}: int) => ...`", param.name.text)))
                }
            };
            param_types.push(ty);
        }

        let outer = self.contexts.last().unwrap();
        let name = format!("{} closure", self.program.functions[outer.function].name);
        let module = outer.module;
        let type_arguments = outer.type_arguments.clone();
        let self_type = outer.self_type.clone();
        let result = result_hint.filter(Type::is_complete);
        let function = self.new_function(name);
        self.program.functions[function].is_closure = true;
        self.push_context(module, function, type_arguments, self_type, result);

        let mut locals = Vec::new();
        for (param, ty) in params.iter().zip(&param_types) {
            locals.push(self.declare(&param.name.text, ty.clone(), true));
        }
        let checked = self.closure_body(body);
        let captures: Vec<usize> = self.context().captures.iter().map(|(outer, _)| *outer).collect();
        let (statements, result) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                self.contexts.pop();
                return Err(error);
            }
        };
        self.finish_function(function, locals, result.clone(), statements);
        Ok(ir::Expr::new(
            ir::ExprKind::Closure { function, captures },
            Type::function(param_types, result),
        ))
    }

    fn closure_body(&mut self, body: &ast::ClosureBody) -> Checked<(Vec<ir::Stmt>, Type)> {
        match body {
            ast::ClosureBody::Block(block) => {
                let errors = self.errors.len();
                let statements = self.function_body(block);
                if self.errors.len() > errors {
                    return Err(Diagnostic::silent(block.span));
                }
                let result = self.context().result.clone().unwrap_or(Type::Void);
                Ok((statements, result))
            }
            ast::ClosureBody::Expr(expr) => match self.context().result.clone() {
                Some(Type::Void) => {
                    let value = self.expr_wanting(expr, Want::Nothing)?;
                    Ok((vec![ir::Stmt::Expr(value)], Type::Void))
                }
                Some(ty) => {
                    let value = self.expr_as(expr, &ty)?;
                    Ok((vec![ir::Stmt::Return(Some(value))], ty))
                }
                None => {
                    let value = self.expr(expr, None)?;
                    match value.ty.clone() {
                        Type::Void | Type::Never => {
                            Ok((vec![ir::Stmt::Expr(value)], Type::Void))
                        }
                        ty => {
                            self.require_known_type(&ty, expr.span)?;
                            Ok((vec![ir::Stmt::Return(Some(value))], ty))
                        }
                    }
                }
            },
        }
    }
}

/// Looks through optionals and results, so `[1]` works where `[int]?` is
/// expected.
fn unwrap_hint(mut hint: Option<&Type>) -> Option<&Type> {
    while let Some(Type::Optional(inner) | Type::Result(inner)) = hint {
        hint = Some(inner);
    }
    hint
}
