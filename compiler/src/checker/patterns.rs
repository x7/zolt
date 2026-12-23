//! Checking `match`, `if let`, and whether every case is covered.

use super::expressions::Want;
use super::{Checked, Checker};
use crate::ast::{self, PatternKind};
use crate::diagnostics::{closest_name, Diagnostic, Span};
use crate::ir::{self, Pattern};
use crate::types::Type;

impl Checker {
    pub(super) fn match_expr(
        &mut self,
        subject: &ast::Expr,
        arms: &[ast::MatchArm],
        want: Want,
        span: Span,
    ) -> Checked<ir::Expr> {
        let subject_ir = self.expr(subject, None)?;
        self.require_known_type(&subject_ir.ty, subject.span)?;

        let mut checked_arms = Vec::new();
        let mut failed = false;
        for arm in arms {
            let checked = self.scoped(|checker| {
                let pattern = checker.pattern(&arm.pattern, &subject_ir.ty)?;
                let guard = match &arm.guard {
                    Some(guard) => Some(checker.expr_as(guard, &Type::Bool)?),
                    None => None,
                };
                let body = checker.block_expr(&arm.body, want)?;
                Ok((pattern, guard, body))
            });
            match self.recover(checked) {
                Some((pattern, guard, body)) => {
                    checked_arms.push((pattern, guard, body, arm.body.span));
                }
                None => failed = true,
            }
        }
        if failed {
            return Err(Diagnostic::silent(span));
        }

        // Arms with a guard might not run, so they don't count as covering
        // anything.
        let rows: Vec<Vec<&Pattern>> = checked_arms
            .iter()
            .filter(|(_, guard, _, _)| guard.is_none())
            .map(|(pattern, _, _, _)| vec![pattern])
            .collect();
        if let Some(missing) = self.find_missing(rows, std::slice::from_ref(&subject_ir.ty)) {
            let keyword = Span {
                end: span.start + 5,
                ..span
            };
            let message = if missing[0] == "_" {
                "this match doesn't handle every value".to_string()
            } else {
                format!("this match doesn't handle `{}`", missing[0])
            };
            return Err(Diagnostic::new(keyword, message)
            .help("add an arm like `_ => ...` for everything else"));
        }

        let mut bodies = Vec::new();
        let mut parts = Vec::new();
        for (pattern, guard, body, span) in checked_arms {
            parts.push((pattern, guard));
            bodies.push((body, span));
        }
        let (bodies, ty) = self.join_branches(bodies, want)?;
        let arms = parts
            .into_iter()
            .zip(bodies)
            .map(|((pattern, guard), body)| ir::Arm {
                pattern,
                guard,
                body,
            })
            .collect();
        Ok(ir::Expr::new(
            ir::ExprKind::Match(Box::new(subject_ir), arms),
            ty,
        ))
    }

    /// The pattern behind `if let name = value`.
    pub(super) fn unwrapping_pattern(
        &mut self,
        name: &ast::Name,
        ty: &Type,
        span: Span,
    ) -> Checked<Pattern> {
        let (Type::Optional(inner) | Type::Result(inner)) = ty else {
            let shown = self.show(ty);
            return Err(Diagnostic::new(
                span,
                format!("`let` needs an optional or a result here, but this is `{shown}`"),
            ));
        };
        let local = self.declare(&name.text, (**inner).clone(), true);
        let bind = Box::new(Pattern::Bind(local));
        Ok(match ty {
            Type::Optional(_) => Pattern::Some(bind),
            _ => Pattern::Ok(bind),
        })
    }

    fn pattern(&mut self, pattern: &ast::Pattern, ty: &Type) -> Checked<Pattern> {
        let mismatch = |checker: &Checker, found: &str| {
            Diagnostic::new(
                pattern.span,
                format!("a value of type `{}` can't be {found}", checker.show(ty)),
            )
        };
        match &pattern.kind {
            PatternKind::Wildcard => Ok(Pattern::Any),
            PatternKind::Int(value) => match ty {
                Type::Int => Ok(Pattern::Int(*value)),
                _ => Err(mismatch(self, "a number")),
            },
            PatternKind::Bool(value) => match ty {
                Type::Bool => Ok(Pattern::Bool(*value)),
                _ => Err(mismatch(self, "true or false")),
            },
            PatternKind::Str(value) => match ty {
                Type::String => Ok(Pattern::Str(value.clone())),
                _ => Err(mismatch(self, "a string")),
            },
            PatternKind::None => match ty {
                Type::Optional(_) => Ok(Pattern::None),
                _ => Err(mismatch(self, "`none`")),
            },
            PatternKind::Bind(name) => {
                // A bare name can be a variant that carries nothing.
                if let Type::Enum(id, _) = ty {
                    let variants = &self.types.enums[*id].variants;
                    let found = variants.iter().position(|(known, _)| *known == name.text);
                    if let Some(index) = found {
                        let count = variants[index].1.len();
                        if count > 0 {
                            return Err(Diagnostic::new(
                                name.span,
                                format!("`{}` carries {}", name.text, values(count)),
                            )
                            .help(format!(
                                "name them, like `{}({})`",
                                name.text,
                                vec!["_"; count].join(", ")
                            )));
                        }
                        return Ok(Pattern::Variant(index, Vec::new()));
                    }
                }
                let local = self.declare(&name.text, ty.clone(), true);
                Ok(Pattern::Bind(local))
            }
            PatternKind::Or(options) => {
                let mut checked = Vec::new();
                for option in options {
                    let before = self.context().locals.len();
                    checked.push(self.pattern(option, ty)?);
                    if self.context().locals.len() > before {
                        return Err(Diagnostic::new(
                            option.span,
                            "patterns joined with `|` can't name values",
                        )
                        .help("use `_` instead, or write separate arms"));
                    }
                }
                Ok(Pattern::Or(checked))
            }
            PatternKind::Variant { name, fields } => self.variant_pattern(pattern, name, fields, ty),
        }
    }

    fn variant_pattern(
        &mut self,
        pattern: &ast::Pattern,
        name: &ast::Name,
        fields: &[ast::Pattern],
        ty: &Type,
    ) -> Checked<Pattern> {
        // `ok()` matches a `void!` that worked.
        if let (Type::Result(inner), "ok", []) = (ty, name.text.as_str(), fields) {
            if **inner == Type::Void {
                return Ok(Pattern::Ok(Box::new(Pattern::Any)));
            }
        }

        let single = |checker: &mut Checker, inner: &Type| {
            let [field] = fields else {
                return Err(Diagnostic::new(
                    pattern.span,
                    format!("`{}` holds one value, but {} listed", name.text, super::count_were(fields.len())),
                ));
            };
            Ok(Box::new(checker.pattern(field, inner)?))
        };
        match (ty, name.text.as_str()) {
            (Type::Optional(inner), "some") => Ok(Pattern::Some(single(self, inner)?)),
            (Type::Result(inner), "ok") => Ok(Pattern::Ok(single(self, inner)?)),
            (Type::Result(_), "err" | "error") => {
                Ok(Pattern::Error(single(self, &Type::String)?))
            }
            (Type::Enum(id, arguments), _) => {
                let info = &self.types.enums[*id];
                let found = info.variants.iter().position(|(known, _)| *known == name.text);
                let Some(index) = found else {
                    let mut diagnostic = Diagnostic::new(
                        name.span,
                        format!("`{}` has no variant called `{}`", info.name, name.text),
                    );
                    let known = info.variants.iter().map(|(known, _)| known.as_str());
                    if let Some(suggestion) = closest_name(&name.text, known) {
                        diagnostic = diagnostic.help(format!("did you mean `{suggestion}`?"));
                    }
                    return Err(diagnostic);
                };
                let types = self.types.variant_fields(*id, arguments, index);
                if types.len() != fields.len() {
                    return Err(Diagnostic::new(
                        pattern.span,
                        format!(
                            "`{}` carries {}, but {} listed",
                            name.text,
                            values(types.len()),
                            super::count_were(fields.len())
                        ),
                    ));
                }
                let fields = fields
                    .iter()
                    .zip(&types)
                    .map(|(field, ty)| self.pattern(field, ty))
                    .collect::<Checked<Vec<Pattern>>>()?;
                Ok(Pattern::Variant(index, fields))
            }
            _ => {
                let shown = self.show(ty);
                Err(Diagnostic::new(
                    pattern.span,
                    format!("a value of type `{shown}` can't be `{}(...)`", name.text),
                ))
            }
        }
    }

    // ----- Finding missing cases -----

    /// Every shape a type can have, or nothing if there are too many to list.
    fn shapes(&self, ty: &Type) -> Option<Vec<(Shape, String, Vec<Type>)>> {
        match ty {
            Type::Bool => Some(vec![
                (Shape::Bool(true), "true".to_string(), Vec::new()),
                (Shape::Bool(false), "false".to_string(), Vec::new()),
            ]),
            Type::Optional(inner) => Some(vec![
                (Shape::Some, "some".to_string(), vec![(**inner).clone()]),
                (Shape::None, "none".to_string(), Vec::new()),
            ]),
            Type::Result(inner) => Some(vec![
                (Shape::Ok, "ok".to_string(), vec![(**inner).clone()]),
                (Shape::Error, "err".to_string(), vec![Type::String]),
            ]),
            Type::Enum(id, arguments) => {
                let variants = &self.types.enums[*id].variants;
                let shapes = variants.iter().enumerate().map(|(index, (name, _))| {
                    let fields = self.types.variant_fields(*id, arguments, index);
                    (Shape::Variant(index), name.clone(), fields)
                });
                Some(shapes.collect())
            }
            _ => None,
        }
    }

    /// Looks for a combination of values that no row matches, and describes
    /// it. Each row holds one pattern per type.
    fn find_missing(&self, rows: Vec<Vec<&Pattern>>, types: &[Type]) -> Option<Vec<String>> {
        let Some((first_type, rest_types)) = types.split_first() else {
            return if rows.is_empty() { Some(Vec::new()) } else { None };
        };

        // Split `a | b` into separate rows.
        let mut expanded: Vec<Vec<&Pattern>> = Vec::new();
        for row in rows {
            expand_options(row, &mut expanded);
        }

        let all_wild = expanded
            .iter()
            .all(|row| matches!(row[0], Pattern::Any | Pattern::Bind(_)));
        let shapes = self.shapes(first_type);
        if all_wild && !expanded.is_empty() || shapes.is_none() {
            let rest = expanded
                .into_iter()
                .filter(|row| matches!(row[0], Pattern::Any | Pattern::Bind(_)))
                .map(|row| row[1..].to_vec())
                .collect();
            let mut missing = self.find_missing(rest, rest_types)?;
            missing.insert(0, "_".to_string());
            return Some(missing);
        }

        for (shape, name, field_types) in shapes.unwrap() {
            let narrowed = expanded
                .iter()
                .filter_map(|row| {
                    let mut fields = shape.fields(row[0], field_types.len())?;
                    fields.extend_from_slice(&row[1..]);
                    Some(fields)
                })
                .collect();
            let mut all_types = field_types.clone();
            all_types.extend_from_slice(rest_types);
            if let Some(mut missing) = self.find_missing(narrowed, &all_types) {
                let rest = missing.split_off(field_types.len());
                let described = if missing.is_empty() {
                    name
                } else {
                    format!("{name}({})", missing.join(", "))
                };
                let mut result = vec![described];
                result.extend(rest);
                return Some(result);
            }
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Bool(bool),
    Some,
    None,
    Ok,
    Error,
    Variant(usize),
}

static ANY: Pattern = Pattern::Any;

impl Shape {
    /// The inner patterns, if this pattern can match a value of this shape.
    fn fields<'a>(self, pattern: &'a Pattern, count: usize) -> Option<Vec<&'a Pattern>> {
        match (self, pattern) {
            (_, Pattern::Any | Pattern::Bind(_)) => Some(vec![&ANY; count]),
            (Shape::Bool(wanted), Pattern::Bool(value)) if wanted == *value => Some(Vec::new()),
            (Shape::None, Pattern::None) => Some(Vec::new()),
            (Shape::Some, Pattern::Some(inner))
            | (Shape::Ok, Pattern::Ok(inner))
            | (Shape::Error, Pattern::Error(inner)) => Some(vec![inner]),
            (Shape::Variant(wanted), Pattern::Variant(index, fields)) if wanted == *index => {
                Some(fields.iter().collect())
            }
            _ => None,
        }
    }
}

fn expand_options<'a>(row: Vec<&'a Pattern>, output: &mut Vec<Vec<&'a Pattern>>) {
    if let Pattern::Or(options) = row[0] {
        for option in options {
            let mut copy = row.clone();
            copy[0] = option;
            expand_options(copy, output);
        }
    } else {
        output.push(row);
    }
}

fn values(count: usize) -> String {
    match count {
        0 => "no values".to_string(),
        1 => "1 value".to_string(),
        _ => format!("{count} values"),
    }
}
