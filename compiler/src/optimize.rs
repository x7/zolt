//! Optimizations on the typed program.
//!
//! Small functions are copied into their callers, and structs that never
//! leave a function are split into separate variables, so they cost no
//! memory at all.

use crate::ir::*;
use crate::types::{Type, TypeTable};
use std::collections::HashMap;

const INLINE_SIZE: usize = 40;
const INLINE_ROUNDS: usize = 3;
const LARGEST_CALLER: usize = 5000;

pub fn optimize(program: &mut Program, types: &TypeTable) {
    for _ in 0..INLINE_ROUNDS {
        let candidates: HashMap<FunctionId, Function> = program
            .functions
            .iter()
            .enumerate()
            .filter(|(id, function)| can_inline(*id, function))
            .map(|(id, function)| (id, function.clone()))
            .collect();
        if candidates.is_empty() {
            break;
        }
        let mut changed = false;
        for (id, function) in program.functions.iter_mut().enumerate() {
            changed |= inline_calls(id, function, &candidates);
        }
        if !changed {
            break;
        }
    }
    for function in &mut program.functions {
        flatten_blocks(&mut function.body);
        split_structs(function, types);
    }
}

// ----- Helpers -----

fn walk_block(statements: &mut Vec<Stmt>, visit: &mut dyn FnMut(&mut Expr)) {
    for statement in statements {
        let visit = std::cell::RefCell::new(&mut *visit);
        statement.visit_children(
            &mut |expr| walk_expr(expr, &mut **visit.borrow_mut()),
            &mut |block| walk_block(block, &mut **visit.borrow_mut()),
        );
    }
}

/// Visits an expression and everything inside it, innermost first.
fn walk_expr(expr: &mut Expr, visit: &mut dyn FnMut(&mut Expr)) {
    {
        let visit = std::cell::RefCell::new(&mut *visit);
        expr.visit_children(
            &mut |child| walk_expr(child, &mut **visit.borrow_mut()),
            &mut |block| walk_block(block, &mut **visit.borrow_mut()),
        );
    }
    visit(expr);
}

fn walk_statements(statements: &mut Vec<Stmt>, visit: &mut dyn FnMut(&mut Vec<Stmt>)) {
    for statement in statements.iter_mut() {
        let visit = std::cell::RefCell::new(&mut *visit);
        statement.visit_children(
            &mut |expr| walk_statements_in(expr, &mut **visit.borrow_mut()),
            &mut |block| walk_statements(block, &mut **visit.borrow_mut()),
        );
    }
    visit(statements);
}

fn walk_statements_in(expr: &mut Expr, visit: &mut dyn FnMut(&mut Vec<Stmt>)) {
    let visit = std::cell::RefCell::new(visit);
    expr.visit_children(
        &mut |child| walk_statements_in(child, &mut **visit.borrow_mut()),
        &mut |block| walk_statements(block, &mut **visit.borrow_mut()),
    );
}

fn count_nodes(statements: &mut Vec<Stmt>) -> usize {
    let mut count = 0;
    walk_block(statements, &mut |_| count += 1);
    count
}

// ----- Inlining -----

/// Only functions with a single return at the very end can be inlined.
fn can_inline(id: FunctionId, function: &Function) -> bool {
    if function.is_closure || function.locals.iter().any(|local| local.captured) {
        return false;
    }
    let returns_nothing = matches!(function.result, Some(Type::Void));
    let ends_well = match function.body.last() {
        Some(Stmt::Return(Some(_))) => true,
        Some(Stmt::Return(None)) => false,
        _ => returns_nothing,
    };
    if !ends_well {
        return false;
    }

    let mut body = function.body.clone();
    let mut allowed = true;
    let mut size = 0;
    walk_block(&mut body, &mut |expr| {
        size += 1;
        match &expr.kind {
            ExprKind::Try(_) | ExprKind::Closure { .. } | ExprKind::Panic(..) => allowed = false,
            ExprKind::Call(callee, _) if *callee == id => allowed = false,
            _ => {}
        }
    });
    let mut returns = 0;
    walk_statements(&mut body, &mut |block| {
        for statement in block.iter() {
            match statement {
                Stmt::Return(_) => returns += 1,
                Stmt::While(..)
                | Stmt::Loop(_)
                | Stmt::ForRange { .. }
                | Stmt::ForArray { .. }
                | Stmt::ForMap { .. } => allowed = false,
                _ => {}
            }
        }
    });
    allowed && size <= INLINE_SIZE && returns == usize::from(!returns_nothing)
}

fn inline_calls(
    id: FunctionId,
    function: &mut Function,
    candidates: &HashMap<FunctionId, Function>,
) -> bool {
    let mut size = count_nodes(&mut function.body);
    let mut changed = false;
    let locals = &mut function.locals;
    walk_block(&mut function.body, &mut |expr| {
        let ExprKind::Call(callee, arguments) = &mut expr.kind else {
            return;
        };
        if *callee == id || size > LARGEST_CALLER {
            return;
        }
        let Some(target) = candidates.get(callee) else {
            return;
        };
        let arguments = std::mem::take(arguments);
        size += INLINE_SIZE;
        changed = true;
        expr.kind = inline_body(target, arguments, locals);
    });
    changed
}

fn inline_body(target: &Function, arguments: Vec<Expr>, locals: &mut Vec<Local>) -> ExprKind {
    // Give the copied function's variables new numbers in the caller.
    let offset = locals.len();
    locals.extend(target.locals.iter().cloned());
    let mut renamed: Vec<LocalId> = (0..target.locals.len()).map(|id| id + offset).collect();

    let is_simple = |expr: &Expr| {
        let mut simple = true;
        walk_expr(&mut expr.clone(), &mut |inner| {
            simple &= !matches!(
                inner.kind,
                ExprKind::Block(..) | ExprKind::Match(..) | ExprKind::If(..)
            );
        });
        simple
    };
    let all_simple = arguments.iter().all(is_simple);

    let mut statements = Vec::new();
    for (&param, argument) in target.params.iter().zip(arguments) {
        if let ExprKind::Local(source) = argument.kind {
            // Use the caller's variable directly when neither can change.
            let is_shared = locals[source].captured;
            if all_simple && !is_shared && !target.locals[param].assigned {
                renamed[param] = source;
                continue;
            }
        }
        statements.push(Stmt::Let(renamed[param], argument));
    }

    let mut body = target.body.clone();
    rename_locals(&mut body, &renamed);
    let value = match body.last() {
        Some(Stmt::Return(Some(_))) => {
            let Some(Stmt::Return(Some(value))) = body.pop() else {
                unreachable!()
            };
            value
        }
        _ => Expr::void(),
    };
    statements.extend(body);
    ExprKind::Block(statements, Box::new(value))
}

fn rename_pattern(pattern: &mut Pattern, names: &[LocalId]) {
    match pattern {
        Pattern::Bind(local) => *local = names[*local],
        Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Error(inner) => {
            rename_pattern(inner, names)
        }
        Pattern::Variant(_, fields) => {
            for field in fields {
                rename_pattern(field, names);
            }
        }
        // Options never bind names, and the rest have none.
        _ => {}
    }
}

fn rename_locals(body: &mut Vec<Stmt>, names: &[LocalId]) {
    walk_block(body, &mut |expr| match &mut expr.kind {
        ExprKind::Local(local) => *local = names[*local],
        ExprKind::Match(_, arms) => {
            for arm in arms {
                rename_pattern(&mut arm.pattern, names);
            }
        }
        _ => {}
    });
    walk_statements(body, &mut |block| {
        for statement in block {
            match statement {
                Stmt::Let(local, _) => *local = names[*local],
                Stmt::Assign {
                    place: Place::Local(local),
                    ..
                } => *local = names[*local],
                Stmt::ForRange { variable, .. } => *variable = names[*variable],
                Stmt::ForArray { index, item, .. } => {
                    *item = names[*item];
                    if let Some(index) = index {
                        *index = names[*index];
                    }
                }
                Stmt::ForMap { key, value, .. } => {
                    *key = names[*key];
                    if let Some(value) = value {
                        *value = names[*value];
                    }
                }
                _ => {}
            }
        }
    });
}

// ----- Splitting structs -----

/// Turns `let x = { a; b }` into `a; let x = b`, which exposes struct
/// literals that came from inlined functions.
fn flatten_blocks(body: &mut Vec<Stmt>) {
    walk_statements(body, &mut |block| {
        let mut output = Vec::with_capacity(block.len());
        for mut statement in std::mem::take(block) {
            loop {
                let value = match &mut statement {
                    Stmt::Let(_, value) | Stmt::Return(Some(value)) => value,
                    Stmt::Assign {
                        place: Place::Local(_),
                        value,
                        ..
                    } => value,
                    _ => break,
                };
                if !matches!(value.kind, ExprKind::Block(..)) {
                    break;
                }
                let ty = value.ty.clone();
                let ExprKind::Block(inner, result) =
                    std::mem::replace(&mut value.kind, ExprKind::Void)
                else {
                    unreachable!()
                };
                if result.ty != ty {
                    // The block never finishes, so its value is a stand-in.
                    value.kind = ExprKind::Block(inner, result);
                    break;
                }
                output.extend(inner);
                *value = *result;
            }
            output.push(statement);
        }
        *block = output;
    });
}

fn split_structs(function: &mut Function, types: &TypeTable) {
    // A struct can be split when every use of it is a field access and every
    // value it gets is a literal.
    let mut can_split: Vec<bool> = function
        .locals
        .iter()
        .map(|local| matches!(local.ty, Type::Struct(..)) && !local.captured)
        .collect();
    if !can_split.contains(&true) {
        return;
    }
    for &param in &function.params {
        can_split[param] = false;
    }

    let mut uses = vec![0isize; function.locals.len()];
    walk_block(&mut function.body, &mut |expr| match &expr.kind {
        ExprKind::Local(local) => uses[*local] += 1,
        ExprKind::Field(object, _) => {
            if let ExprKind::Local(local) = object.kind {
                uses[local] -= 1;
            }
        }
        ExprKind::Match(_, arms) => {
            for arm in arms {
                forbid_bound(&arm.pattern, &mut can_split);
            }
        }
        _ => {}
    });
    let mut created = vec![false; function.locals.len()];
    walk_statements(&mut function.body, &mut |block| {
        for statement in block.iter() {
            match statement {
                Stmt::Let(local, value) => {
                    created[*local] = true;
                    can_split[*local] &= matches!(value.kind, ExprKind::Struct(_));
                }
                Stmt::Assign { place, value, .. } => match place {
                    Place::Local(local) => {
                        can_split[*local] &= matches!(value.kind, ExprKind::Struct(_));
                    }
                    Place::Field(object, _) => {
                        if let ExprKind::Local(local) = object.kind {
                            uses[local] -= 1;
                        }
                    }
                    _ => {}
                },
                Stmt::ForArray { item, .. } => can_split[*item] = false,
                Stmt::ForMap { key, value, .. } => {
                    can_split[*key] = false;
                    if let Some(value) = value {
                        can_split[*value] = false;
                    }
                }
                _ => {}
            }
        }
    });

    let mut parts: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for local in 0..can_split.len() {
        if !can_split[local] || !created[local] || uses[local] != 0 {
            continue;
        }
        let Type::Struct(id, arguments) = function.locals[local].ty.clone() else {
            continue;
        };
        let mut fields = Vec::new();
        for (_, ty) in types.struct_fields(id, &arguments) {
            fields.push(function.locals.len());
            function.locals.push(Local {
                ty,
                captured: false,
                assigned: true,
                boxed: false,
            });
        }
        parts.insert(local, fields);
    }
    if parts.is_empty() {
        return;
    }

    let locals = &mut function.locals;
    walk_statements(&mut function.body, &mut |block| {
        let mut output = Vec::with_capacity(block.len());
        for statement in std::mem::take(block) {
            match statement {
                Stmt::Let(local, value) if parts.contains_key(&local) => {
                    split_value(&parts[&local], value, locals, &mut output);
                }
                Stmt::Assign {
                    place: Place::Local(local),
                    value,
                    ..
                } if parts.contains_key(&local) => {
                    split_value(&parts[&local], value, locals, &mut output);
                }
                Stmt::Assign {
                    place: Place::Field(object, index),
                    operator,
                    value,
                    span,
                } => {
                    let place = match object.kind {
                        ExprKind::Local(local) if parts.contains_key(&local) => {
                            Place::Local(parts[&local][index])
                        }
                        _ => Place::Field(object, index),
                    };
                    output.push(Stmt::Assign {
                        place,
                        operator,
                        value,
                        span,
                    });
                }
                other => output.push(other),
            }
        }
        *block = output;
    });
    walk_block(&mut function.body, &mut |expr| {
        if let ExprKind::Field(object, index) = &expr.kind {
            if let ExprKind::Local(local) = object.kind {
                if let Some(fields) = parts.get(&local) {
                    expr.kind = ExprKind::Local(fields[*index]);
                }
            }
        }
    });
}

/// Works out all new field values before storing any, because they can refer
/// to the old ones.
fn split_value(
    fields: &[LocalId],
    value: Expr,
    locals: &mut Vec<Local>,
    output: &mut Vec<Stmt>,
) {
    let ExprKind::Struct(values) = value.kind else {
        unreachable!("only struct literals are split");
    };
    let mut copies = Vec::new();
    for value in values {
        let ty = value.ty.clone();
        let temporary = locals.len();
        locals.push(Local {
            ty: ty.clone(),
            captured: false,
            assigned: false,
            boxed: false,
        });
        output.push(Stmt::Let(temporary, value));
        copies.push(Expr::new(ExprKind::Local(temporary), ty));
    }
    for (&field, copy) in fields.iter().zip(copies) {
        output.push(Stmt::Let(field, copy));
    }
}

fn forbid_bound(pattern: &Pattern, can_split: &mut [bool]) {
    match pattern {
        Pattern::Bind(local) => can_split[*local] = false,
        Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Error(inner) => {
            forbid_bound(inner, can_split)
        }
        Pattern::Variant(_, fields) => {
            for field in fields {
                forbid_bound(field, can_split);
            }
        }
        _ => {}
    }
}
