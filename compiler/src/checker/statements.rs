//! Checking statements and blocks.

use super::expressions::Want;
use super::{Checked, Checker};
use crate::ast::{self, StmtKind};
use crate::diagnostics::Diagnostic;
use crate::ir;
use crate::types::Type;

impl Checker {
    /// Checks a block for its effects. The flag says whether running it can
    /// reach the end, as opposed to always returning or looping.
    pub(super) fn block_statements(&mut self, block: &ast::Block) -> (Vec<ir::Stmt>, bool) {
        self.scoped(|checker| checker.statements(&block.statements))
    }

    pub(super) fn statements(&mut self, statements: &[ast::Stmt]) -> (Vec<ir::Stmt>, bool) {
        let mut output = Vec::new();
        let mut finishes = true;
        for statement in statements {
            let checked = self.statement(statement, &mut output);
            // After an error, assume the worst so that no extra "missing
            // return" message shows up.
            finishes &= self.recover(checked).unwrap_or(false);
        }
        (output, finishes)
    }

    /// Checks one statement and says whether execution can continue after it.
    fn statement(&mut self, statement: &ast::Stmt, output: &mut Vec<ir::Stmt>) -> Checked<bool> {
        let span = statement.span;
        match &statement.kind {
            StmtKind::Let {
                name,
                mutable,
                ty,
                value,
            } => {
                let annotated = match ty {
                    Some(ty) => Some(self.type_from_ast(ty)),
                    None => None,
                };
                let checked = match &annotated {
                    Some(Ok(ty)) => self.expr_as(value, ty),
                    Some(Err(error)) => Err(error.clone()),
                    None => self.expr(value, None).and_then(|value_ir| {
                        // `let _ = ...` throws a value away on purpose.
                        if name.text != "_" && value_ir.ty != Type::Never {
                            self.require_known_type(&value_ir.ty, value.span)?;
                        }
                        Ok(value_ir)
                    }),
                };
                match checked {
                    Ok(value) => {
                        let finishes = value.ty != Type::Never;
                        if name.text == "_" {
                            output.push(ir::Stmt::Expr(value));
                        } else {
                            let ty = annotated
                                .and_then(|ty| ty.ok())
                                .unwrap_or_else(|| value.ty.clone());
                            let local = self.declare(&name.text, ty, *mutable);
                            output.push(ir::Stmt::Let(local, value));
                        }
                        Ok(finishes)
                    }
                    Err(error) => {
                        let ty = annotated.and_then(|ty| ty.ok()).unwrap_or(Type::Poison);
                        self.declare(&name.text, ty, *mutable);
                        Err(error)
                    }
                }
            }
            StmtKind::Assign {
                target,
                operator,
                value,
            } => {
                let statement = self.assignment(target, *operator, value, span)?;
                output.push(statement);
                Ok(true)
            }
            StmtKind::While { condition, body } => self.while_loop(condition, body, output),
            StmtKind::For {
                first,
                second,
                iterable,
                body,
            } => {
                let statement = self.for_loop(first.as_ref(), second, iterable, body)?;
                output.push(statement);
                Ok(true)
            }
            StmtKind::Return(value) => {
                let value = self.return_value(value.as_ref(), span)?;
                output.push(ir::Stmt::Return(value));
                Ok(false)
            }
            StmtKind::Break | StmtKind::Continue => {
                let is_break = matches!(statement.kind, StmtKind::Break);
                if self.context().loops == 0 {
                    let word = if is_break { "break" } else { "continue" };
                    return Err(Diagnostic::new(
                        span,
                        format!("`{word}` only works inside a loop"),
                    ));
                }
                output.push(if is_break {
                    ir::Stmt::Break
                } else {
                    ir::Stmt::Continue
                });
                Ok(false)
            }
            StmtKind::Spawn(expr) => {
                self.spawn(expr, output)?;
                Ok(true)
            }
            StmtKind::Expr(expr) => {
                let value = self.discarded(expr)?;
                let finishes = value.ty != Type::Never;
                output.push(ir::Stmt::Expr(value));
                Ok(finishes)
            }
        }
    }

    /// Checks an expression whose value is not used.
    pub(super) fn discarded(&mut self, expr: &ast::Expr) -> Checked<ir::Expr> {
        let value = self.expr_wanting(expr, Want::Nothing)?;
        match value.ty {
            Type::Result(_) => Err(Diagnostic::new(
                expr.span,
                "this can fail, but the error is never looked at",
            )
            .help("put `try` in front to pass the error on, or `let _ =` to ignore it")),
            Type::Error => Err(Diagnostic::new(expr.span, "this error isn't used")
                .help("did you mean `return error(...)`?")),
            _ => Ok(value),
        }
    }

    fn return_value(
        &mut self,
        value: Option<&ast::Expr>,
        span: crate::diagnostics::Span,
    ) -> Checked<Option<ir::Expr>> {
        let expected = self.context().result.clone();
        match (value, expected) {
            (None, None) => {
                self.context().result = Some(Type::Void);
                Ok(None)
            }
            (None, Some(Type::Void)) => Ok(None),
            (None, Some(Type::Result(inner))) if *inner == Type::Void => Ok(None),
            (None, Some(ty)) => {
                let ty = self.show(&ty);
                Err(Diagnostic::new(
                    span,
                    format!("this function has to return `{ty}`"),
                ))
            }
            (Some(value), Some(Type::Void)) => {
                let checked = self.expr(value, None)?;
                if matches!(checked.ty, Type::Void | Type::Never) {
                    return Ok(Some(checked));
                }
                let ty = self.show(&checked.ty);
                Err(
                    Diagnostic::new(value.span, "this function doesn't return a value").help(
                        format!("add `-> {ty}` after the parameters if it should"),
                    ),
                )
            }
            (Some(value), Some(ty)) => Ok(Some(self.expr_as(value, &ty)?)),
            (Some(value), None) => {
                let checked = self.expr(value, None)?;
                if checked.ty != Type::Void {
                    self.require_known_type(&checked.ty, value.span)?;
                }
                self.context().result = Some(checked.ty.clone());
                Ok(Some(checked))
            }
        }
    }

    fn assignment(
        &mut self,
        target: &ast::Expr,
        operator: Option<ast::BinaryOp>,
        value: &ast::Expr,
        span: crate::diagnostics::Span,
    ) -> Checked<ir::Stmt> {
        let (place, ty) = self.place(target, operator.is_some())?;
        let value = match operator {
            None => self.expr_as(value, &ty)?,
            Some(operator) => {
                let supported = match ty {
                    Type::Int | Type::Float => true,
                    Type::String => operator == ast::BinaryOp::Add,
                    _ => false,
                };
                if !supported {
                    let ty = self.show(&ty);
                    return Err(Diagnostic::new(
                        span,
                        format!("`{}=` doesn't work on `{ty}`", operator.symbol()),
                    ));
                }
                self.expr_as(value, &ty)?
            }
        };
        Ok(ir::Stmt::Assign {
            place,
            operator,
            value,
            span: target.span,
        })
    }

    fn place(&mut self, target: &ast::Expr, is_update: bool) -> Checked<(ir::Place, Type)> {
        match &target.kind {
            ast::ExprKind::Name(name, _) => {
                if let Some(variable) = self.lookup(name) {
                    let ty = self.context().locals[variable.local].ty.clone();
                    if ty == Type::Poison {
                        return Err(Diagnostic::silent(target.span));
                    }
                    if !variable.mutable {
                        return Err(Diagnostic::new(
                            target.span,
                            format!("`{name}` can't be changed"),
                        )
                        .help(format!("declare it with `let {name}` to allow changes")));
                    }
                    self.mark_assigned(variable.local);
                    return Ok((ir::Place::Local(variable.local), ty));
                }
                if let Some(id) = self.find_global(name) {
                    let value = self.global(id, target.span)?;
                    if !self.globals[id].ast.mutable {
                        return Err(Diagnostic::new(
                            target.span,
                            format!("`{name}` can't be changed"),
                        )
                        .help(format!("declare it with `let {name}` to allow changes")));
                    }
                    return Ok((ir::Place::Global(id), value.ty));
                }
                // Reports the unknown name.
                self.expr(target, None)?;
                Err(Diagnostic::new(target.span, "this can't be assigned to"))
            }
            ast::ExprKind::Field(..) | ast::ExprKind::Index(..) => {
                let expr = self.expr(target, None)?;
                match expr.kind {
                    ir::ExprKind::Field(object, index) => {
                        Ok((ir::Place::Field(*object, index), expr.ty))
                    }
                    ir::ExprKind::Index(array, index, _) => {
                        Ok((ir::Place::Index(*array, *index), expr.ty))
                    }
                    ir::ExprKind::MapGet(map, key) => {
                        if is_update {
                            return Err(Diagnostic::new(
                                target.span,
                                "this key might not be in the map yet",
                            )
                            .help("write it out, like `m[k] = (m[k] ?? 0) + 1`"));
                        }
                        let Type::Map(_, value) = map.ty.clone() else {
                            unreachable!()
                        };
                        Ok((ir::Place::MapEntry(*map, *key), (*value).clone()))
                    }
                    ir::ExprKind::Global(id) => {
                        if !self.globals[id].ast.mutable {
                            return Err(Diagnostic::new(target.span, "this can't be changed"));
                        }
                        Ok((ir::Place::Global(id), expr.ty))
                    }
                    _ => Err(Diagnostic::new(target.span, "this can't be assigned to")),
                }
            }
            _ => Err(Diagnostic::new(target.span, "this can't be assigned to")),
        }
    }

    // ----- Loops -----

    fn loop_body(&mut self, body: &ast::Block) -> Vec<ir::Stmt> {
        self.context().loops += 1;
        let (statements, _) = self.block_statements(body);
        self.context().loops -= 1;
        statements
    }

    fn while_loop(
        &mut self,
        condition: &ast::Condition,
        body: &ast::Block,
        output: &mut Vec<ir::Stmt>,
    ) -> Checked<bool> {
        match condition {
            ast::Condition::Bool(condition) => {
                let checked = self.expr_as(condition, &Type::Bool);
                let checked = self.recover(checked);
                let statements = self.loop_body(body);
                let Some(checked) = checked else {
                    return Ok(true);
                };
                // `while true` only ends at a `break`.
                if matches!(checked.kind, ir::ExprKind::Bool(true)) {
                    let has_break = contains_break(&statements);
                    output.push(ir::Stmt::Loop(statements));
                    return Ok(has_break);
                }
                output.push(ir::Stmt::While(checked, statements));
            }
            ast::Condition::Let(name, subject) => {
                let subject_ir = self.expr(subject, None)?;
                let body = self.scoped(|checker| -> Checked<ir::Expr> {
                    let pattern = checker.unwrapping_pattern(name, &subject_ir.ty, subject.span)?;
                    let statements = checker.loop_body(body);
                    let run = ir::Arm {
                        pattern,
                        guard: None,
                        body: ir::Expr::new(
                            ir::ExprKind::Block(statements, Box::new(ir::Expr::void())),
                            Type::Void,
                        ),
                    };
                    let stop = ir::Arm {
                        pattern: ir::Pattern::Any,
                        guard: None,
                        body: ir::Expr::new(
                            ir::ExprKind::Block(vec![ir::Stmt::Break], Box::new(ir::Expr::void())),
                            Type::Never,
                        ),
                    };
                    let kind = ir::ExprKind::Match(Box::new(subject_ir), vec![run, stop]);
                    Ok(ir::Expr::new(kind, Type::Void))
                })?;
                output.push(ir::Stmt::Loop(vec![ir::Stmt::Expr(body)]));
            }
        }
        Ok(true)
    }

    fn for_loop(
        &mut self,
        first: Option<&ast::Name>,
        second: &ast::Name,
        iterable: &ast::Expr,
        body: &ast::Block,
    ) -> Checked<ir::Stmt> {
        if let ast::ExprKind::Range {
            start,
            end,
            inclusive,
        } = &iterable.kind
        {
            if let Some(first) = first {
                return Err(Diagnostic::new(
                    first.span,
                    "a range only gives one value at a time",
                ));
            }
            let start = self.expr_as(start, &Type::Int)?;
            let end = self.expr_as(end, &Type::Int)?;
            return self.scoped(|checker| {
                let variable = checker.declare(&second.text, Type::Int, false);
                Ok(ir::Stmt::ForRange {
                    variable,
                    start,
                    end,
                    inclusive: *inclusive,
                    body: checker.loop_body(body),
                })
            });
        }

        let checked = self.expr(iterable, None);
        let mut items = match checked {
            Ok(items) => items,
            Err(error) => {
                // Still check the body, with the variables as unknown.
                self.scoped(|checker| {
                    if let Some(first) = first {
                        checker.declare(&first.text, Type::Poison, false);
                    }
                    checker.declare(&second.text, Type::Poison, false);
                    checker.loop_body(body);
                });
                return Err(error);
            }
        };
        if items.ty == Type::String {
            items = self.call_prelude("string_chars", vec![items], Type::array(Type::String));
        }

        match items.ty.clone() {
            Type::Array(item) => self.scoped(|checker| {
                let index = first.map(|name| checker.declare(&name.text, Type::Int, false));
                let item = checker.declare(&second.text, (*item).clone(), false);
                Ok(ir::Stmt::ForArray {
                    index,
                    item,
                    array: items,
                    body: checker.loop_body(body),
                })
            }),
            Type::Map(key_type, value_type) => self.scoped(|checker| {
                let key_name = first.unwrap_or(second);
                let key = checker.declare(&key_name.text, (*key_type).clone(), false);
                let value =
                    first.map(|_| checker.declare(&second.text, (*value_type).clone(), false));
                Ok(ir::Stmt::ForMap {
                    key,
                    value,
                    map: items,
                    body: checker.loop_body(body),
                })
            }),
            Type::Channel(item) if first.is_none() => {
                // Same as `while let item = channel.recv()`.
                self.scoped(|checker| {
                    let channel = checker.new_local(items.ty.clone());
                    let channel_value =
                        ir::Expr::new(ir::ExprKind::Local(channel), items.ty.clone());
                    let received = checker.call_prelude(
                        "channel_recv",
                        vec![channel_value],
                        Type::Optional(item.clone()),
                    );
                    let local = checker.declare(&second.text, (*item).clone(), false);
                    let statements = checker.loop_body(body);
                    let run = ir::Arm {
                        pattern: ir::Pattern::Some(Box::new(ir::Pattern::Bind(local))),
                        guard: None,
                        body: ir::Expr::new(
                            ir::ExprKind::Block(statements, Box::new(ir::Expr::void())),
                            Type::Void,
                        ),
                    };
                    let stop = ir::Arm {
                        pattern: ir::Pattern::Any,
                        guard: None,
                        body: ir::Expr::new(
                            ir::ExprKind::Block(vec![ir::Stmt::Break], Box::new(ir::Expr::void())),
                            Type::Never,
                        ),
                    };
                    let receive = ir::Expr::new(
                        ir::ExprKind::Match(Box::new(received), vec![run, stop]),
                        Type::Void,
                    );
                    let whole = ir::Expr::new(
                        ir::ExprKind::Block(
                            vec![
                                ir::Stmt::Let(channel, items),
                                ir::Stmt::Loop(vec![ir::Stmt::Expr(receive)]),
                            ],
                            Box::new(ir::Expr::void()),
                        ),
                        Type::Void,
                    );
                    Ok(ir::Stmt::Expr(whole))
                })
            }
            ty => {
                let shown = self.show(&ty);
                let mut diagnostic = Diagnostic::new(
                    iterable.span,
                    format!("can't loop over a value of type `{shown}`"),
                );
                if ty == Type::Int {
                    diagnostic = diagnostic.help("use a range, like `for i in 0..n`");
                }
                Err(diagnostic)
            }
        }
    }

    // ----- Tasks -----

    /// `spawn f(x)` works out the arguments right away and runs the call in a
    /// new task.
    fn spawn(&mut self, expr: &ast::Expr, output: &mut Vec<ir::Stmt>) -> Checked<()> {
        self.scoped(|checker| {
            let mut task = expr.clone();
            if let ast::ExprKind::Call(callee, arguments) = &mut task.kind {
                if let ast::ExprKind::Field(object, _, _) = &mut callee.kind {
                    checker.hoist(object, output)?;
                }
                for argument in arguments {
                    checker.hoist(argument, output)?;
                }
            } else if !matches!(task.kind, ast::ExprKind::Block(_)) {
                return Err(
                    Diagnostic::new(expr.span, "`spawn` needs a call or a block")
                        .help("like `spawn work(1)` or `spawn { ... }`"),
                );
            }
            let body = match task.kind {
                ast::ExprKind::Block(block) => ast::ClosureBody::Block(block),
                _ => ast::ClosureBody::Expr(Box::new(task)),
            };
            let hint = Type::function(Vec::new(), Type::Void);
            let closure = checker.closure(&[], &body, Some(&hint), expr.span)?;
            let call = checker.call_prelude("start_task", vec![closure], Type::Void);
            output.push(ir::Stmt::Expr(call));
            Ok(())
        })
    }

    /// Moves an argument into a variable of its own, unless it is a literal
    /// that means the same thing whenever it is evaluated.
    fn hoist(&mut self, argument: &mut ast::Expr, output: &mut Vec<ir::Stmt>) -> Checked<()> {
        let is_literal = matches!(
            argument.kind,
            ast::ExprKind::Int(_)
                | ast::ExprKind::Float(_)
                | ast::ExprKind::Bool(_)
                | ast::ExprKind::None
                | ast::ExprKind::Array(_)
                | ast::ExprKind::Map(_)
                | ast::ExprKind::Closure { .. }
        );
        if is_literal || self.path(argument).is_some() {
            return Ok(());
        }
        let value = self.expr(argument, None)?;
        self.require_known_type(&value.ty, argument.span)?;
        let name = format!("spawn {}", output.len());
        let local = self.declare(&name, value.ty.clone(), false);
        output.push(ir::Stmt::Let(local, value));
        argument.kind = ast::ExprKind::Name(name, Vec::new());
        Ok(())
    }
}

/// Whether a loop body can break out of its own loop.
fn contains_break(statements: &[ir::Stmt]) -> bool {
    statements.iter().any(|statement| match statement {
        ir::Stmt::Break => true,
        ir::Stmt::Expr(expr) | ir::Stmt::Let(_, expr) => expr_contains_break(expr),
        _ => false,
    })
}

fn expr_contains_break(expr: &ir::Expr) -> bool {
    match &expr.kind {
        ir::ExprKind::Block(statements, value) => {
            contains_break(statements) || expr_contains_break(value)
        }
        ir::ExprKind::If(_, then_value, else_value) => {
            expr_contains_break(then_value) || expr_contains_break(else_value)
        }
        ir::ExprKind::Match(_, arms) => arms.iter().any(|arm| expr_contains_break(&arm.body)),
        _ => false,
    }
}
