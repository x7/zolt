//! Checking calls: functions, methods, constructors and built-ins.

use super::{Checked, Checker, DeclarationId, ModuleId, TypeName, PRELUDE};
use crate::ast::{self, BinaryOp, ExprKind};
use crate::diagnostics::{closest_name, Diagnostic, Span};
use crate::ir;
use crate::types::{Bindings, Type};
use std::rc::Rc;

/// Something with a name that isn't a value: `json` or `json.Value`.
pub(super) enum Path {
    Module(ModuleId),
    Type(TypeName, Vec<ast::TypeExpr>),
}

impl Checker {
    // ----- Looking things up -----

    pub(super) fn find_function(&self, module: ModuleId, name: &str) -> Option<DeclarationId> {
        self.scopes[module]
            .functions
            .get(name)
            .or_else(|| self.scopes[PRELUDE].functions.get(name))
            .copied()
    }

    fn is_variable(&self, name: &str) -> bool {
        self.contexts
            .iter()
            .flat_map(|context| context.scopes.iter().flatten())
            .any(|variable| variable.name == name)
    }

    pub(super) fn path(&self, expr: &ast::Expr) -> Option<Path> {
        match &expr.kind {
            ExprKind::Name(name, arguments) => {
                if self.is_variable(name) {
                    return None;
                }
                let scope = &self.scopes[self.module()];
                let prelude = &self.scopes[PRELUDE];
                let ty = scope.types.get(name).or_else(|| prelude.types.get(name));
                if let Some(ty) = ty {
                    return Some(Path::Type(*ty, arguments.clone()));
                }
                scope.modules.get(name).map(|&module| Path::Module(module))
            }
            ExprKind::Field(object, name, arguments) => match self.path(object)? {
                Path::Module(module) => {
                    let ty = self.scopes[module].types.get(&name.text)?;
                    Some(Path::Type(*ty, arguments.clone()))
                }
                Path::Type(..) => None,
            },
            _ => None,
        }
    }

    /// `module.name` or `Type.name` used as a value.
    pub(super) fn path_value(
        &mut self,
        path: Path,
        name: &ast::Name,
        type_arguments: &[ast::TypeExpr],
        hint: Option<&Type>,
    ) -> Checked<ir::Expr> {
        match path {
            Path::Module(module) => {
                if let Some(&id) = self.scopes[module].globals.get(&name.text) {
                    return self.global(id, name.span);
                }
                if let Some(&id) = self.scopes[module].functions.get(&name.text) {
                    return self.function_value(id, type_arguments, hint, name.span);
                }
                Err(self.unknown_in_module(module, name))
            }
            Path::Type(TypeName::Enum(id), arguments) => {
                let variants = &self.types.enums[id].variants;
                let found = variants.iter().position(|(known, _)| *known == name.text);
                match found {
                    Some(index) if variants[index].1.is_empty() => {
                        self.variant(id, index, &arguments, &[], hint, name.span)
                    }
                    Some(_) => Err(Diagnostic::new(
                        name.span,
                        format!("`{}` needs its values, like `{0}(...)`", name.text),
                    )),
                    None => Err(self.unknown_in_type(TypeName::Enum(id), name)),
                }
            }
            Path::Type(ty, _) => Err(self.unknown_in_type(ty, name)),
        }
    }

    fn unknown_in_module(&self, module: ModuleId, name: &ast::Name) -> Diagnostic {
        let scope = &self.scopes[module];
        let diagnostic = Diagnostic::new(
            name.span,
            format!(
                "`{}` has nothing called `{}`",
                self.modules[module].name, name.text
            ),
        );
        let known = scope
            .functions
            .keys()
            .chain(scope.globals.keys())
            .chain(scope.types.keys());
        match closest_name(&name.text, known.map(String::as_str)) {
            Some(suggestion) => diagnostic.help(format!("did you mean `{suggestion}`?")),
            None => diagnostic,
        }
    }

    fn unknown_in_type(&self, ty: TypeName, name: &ast::Name) -> Diagnostic {
        let (is_struct, id) = match ty {
            TypeName::Struct(id) => (true, id),
            TypeName::Enum(id) => (false, id),
        };
        let mut known: Vec<&str> = self
            .methods
            .keys()
            .filter(|(kind, owner, _)| *kind == is_struct && *owner == id)
            .map(|(_, _, name)| name.as_str())
            .collect();
        let type_name = if is_struct {
            &self.types.structs[id].name
        } else {
            let info = &self.types.enums[id];
            known.extend(info.variants.iter().map(|(name, _)| name.as_str()));
            &info.name
        };
        let diagnostic = Diagnostic::new(
            name.span,
            format!("`{type_name}` has nothing called `{}`", name.text),
        );
        match closest_name(&name.text, known.into_iter()) {
            Some(suggestion) => diagnostic.help(format!("did you mean `{suggestion}`?")),
            None => diagnostic,
        }
    }

    /// The error for a field or method that doesn't exist.
    pub(super) fn unknown_member(&self, ty: &Type, name: &ast::Name, is_call: bool) -> Diagnostic {
        if *ty == Type::Poison {
            return Diagnostic::silent(name.span);
        }
        let kind = if is_call { "method" } else { "field" };
        let diagnostic = Diagnostic::new(
            name.span,
            format!("`{}` has no {kind} called `{}`", self.show(ty), name.text),
        );

        let mut known: Vec<String> = Vec::new();
        let owner = match ty {
            Type::Struct(id, _) => Some((true, *id)),
            Type::Enum(id, _) => Some((false, *id)),
            _ => None,
        };
        if let Some(owner) = owner {
            let methods = self.methods.keys();
            known.extend(
                methods
                    .filter(|(kind, id, _)| (*kind, *id) == owner)
                    .map(|(_, _, name)| name.clone()),
            );
            if let Type::Struct(id, _) = ty {
                let fields = self.types.structs[*id].fields.iter();
                known.extend(fields.map(|(name, _)| name.clone()));
            }
        }
        for prefix in self.method_prefixes(ty) {
            let functions = self.scopes[PRELUDE].functions.keys();
            known.extend(functions.filter_map(|name| Some(name.strip_prefix(&prefix)?.to_string())));
        }

        if !is_call && known.contains(&name.text) {
            return diagnostic.help(format!("it's a method, so call it: `{}()`", name.text));
        }
        let familiar = match name.text.as_str() {
            "length" | "size" | "count" | "len" => Some("use `.len()`"),
            "forEach" | "each" => Some("use a loop: `for item in items { ... }`"),
            "indexOf" => Some("use `.index_of(...)`"),
            "includes" | "has" => Some("use `.contains(...)`"),
            "toUpperCase" => Some("use `.upper()`"),
            "toLowerCase" => Some("use `.lower()`"),
            "toString" => Some("use `\"{value}\"`"),
            "append" | "add" => Some("use `.push(...)`"),
            _ => None,
        };
        if let Some(help) = familiar {
            return diagnostic.help(help);
        }
        if let Type::Optional(_) = ty {
            return diagnostic.help("it might be `none`; unwrap it with `if let`, `??` or `match`");
        }
        if let Type::Result(_) = ty {
            return diagnostic.help("it might have failed; unwrap it with `try`, `??` or `match`");
        }
        match closest_name(&name.text, known.iter().map(String::as_str)) {
            Some(suggestion) => diagnostic.help(format!("did you mean `{suggestion}`?")),
            None => diagnostic,
        }
    }

    // ----- Calls -----

    pub(super) fn call(
        &mut self,
        callee: &ast::Expr,
        arguments: &[ast::Expr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        match &callee.kind {
            ExprKind::Name(name, type_arguments) if !self.is_variable(name) => {
                if self.find_global(name).is_none() {
                    if let Some(id) = self.find_function(self.module(), name) {
                        let bindings = self.function_bindings(id, type_arguments, span)?;
                        return self.call_function(id, bindings, None, arguments, hint, span);
                    }
                    let built_in = self.built_in(name, type_arguments, arguments, hint, span)?;
                    if let Some(result) = built_in {
                        return Ok(result);
                    }
                    if let Some(Path::Type(..)) = self.path(callee) {
                        return Err(Diagnostic::new(
                            callee.span,
                            format!("`{name}` is a type and can't be called"),
                        )
                        .help(format!("create one with `{name} {{ ... }}`")));
                    }
                }
            }
            ExprKind::Field(object, name, type_arguments) => {
                if let Some(path) = self.path(object) {
                    return self.call_path(path, name, type_arguments, arguments, hint, span);
                }
                return self.call_method(object, name, type_arguments, arguments, hint, span);
            }
            _ => {}
        }
        let function = self.expr(callee, None)?;
        self.call_value(function, arguments, span)
    }

    fn call_value(
        &mut self,
        function: ir::Expr,
        arguments: &[ast::Expr],
        span: Span,
    ) -> Checked<ir::Expr> {
        let Type::Function(params, result) = function.ty.clone() else {
            let shown = self.show(&function.ty);
            return Err(Diagnostic::new(
                span,
                format!("a value of type `{shown}` can't be called"),
            ));
        };
        check_count("this function", params.len(), arguments.len(), span)?;
        let mut checked = Vec::new();
        for (argument, ty) in arguments.iter().zip(params.iter()) {
            checked.push(self.expr_as(argument, ty)?);
        }
        Ok(ir::Expr::new(
            ir::ExprKind::CallValue(Box::new(function), checked),
            (*result).clone(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn call_path(
        &mut self,
        path: Path,
        name: &ast::Name,
        own_arguments: &[ast::TypeExpr],
        arguments: &[ast::Expr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let (ty, type_arguments) = match path {
            Path::Module(module) => {
                if let Some(&id) = self.scopes[module].functions.get(&name.text) {
                    let bindings = self.function_bindings(id, own_arguments, span)?;
                    return self.call_function(id, bindings, None, arguments, hint, span);
                }
                if let Some(&id) = self.scopes[module].globals.get(&name.text) {
                    let function = self.global(id, name.span)?;
                    return self.call_value(function, arguments, span);
                }
                return Err(self.unknown_in_module(module, name));
            }
            Path::Type(ty, arguments) => (ty, arguments),
        };

        if let TypeName::Enum(id) = ty {
            let variants = &self.types.enums[id].variants;
            let found = variants.iter().position(|(known, _)| *known == name.text);
            if let Some(index) = found {
                return self.variant(id, index, &type_arguments, arguments, hint, span);
            }
        }
        let (key, params) = match ty {
            TypeName::Struct(id) => (
                (true, id, name.text.clone()),
                self.types.structs[id].type_params.clone(),
            ),
            TypeName::Enum(id) => (
                (false, id, name.text.clone()),
                self.types.enums[id].type_params.clone(),
            ),
        };
        let Some(&method) = self.methods.get(&key) else {
            return Err(self.unknown_in_type(ty, name));
        };
        let mut bindings = self.explicit_bindings(&params, &type_arguments, span)?;
        bindings.extend(self.function_bindings(method, own_arguments, span)?);
        // `User.greet(user)` works too, with `self` as the first argument.
        self.call_function(method, bindings, None, arguments, hint, span)
    }

    fn variant(
        &mut self,
        id: usize,
        index: usize,
        type_arguments: &[ast::TypeExpr],
        arguments: &[ast::Expr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let info = &self.types.enums[id];
        let type_params = info.type_params.clone();
        let (name, params) = info.variants[index].clone();
        let all_params = type_params.iter().cloned().map(Type::Param).collect();
        let result = Type::Enum(id, all_params);
        let bindings = self.explicit_bindings(&type_params, type_arguments, span)?;
        let (bindings, checked) = self.infer_arguments(
            &name,
            &type_params,
            bindings,
            &params,
            arguments,
            &result,
            hint,
            span,
        )?;
        Ok(ir::Expr::new(
            ir::ExprKind::Variant(index, checked),
            result.substitute(&bindings),
        ))
    }

    /// Built-in methods are functions in the prelude named after the type
    /// they work on, like `array_map` or `array_int_sum`.
    fn method_prefixes(&self, ty: &Type) -> Vec<String> {
        let names: &[&str] = match ty {
            Type::Array(item) => match **item {
                Type::Int => &["array_int_", "array_"],
                Type::Float => &["array_float_", "array_"],
                Type::String => &["array_string_", "array_"],
                _ => &["array_"],
            },
            Type::Map(..) => &["map_"],
            Type::String => &["string_"],
            Type::Int => &["int_"],
            Type::Float => &["float_"],
            Type::Channel(_) => &["channel_"],
            Type::Optional(_) => &["optional_"],
            Type::Result(_) => &["result_"],
            _ => &[],
        };
        names.iter().map(|name| name.to_string()).collect()
    }

    fn call_method(
        &mut self,
        object: &ast::Expr,
        name: &ast::Name,
        type_arguments: &[ast::TypeExpr],
        arguments: &[ast::Expr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let object_ir = self.expr(object, None)?;
        let ty = object_ir.ty.clone();

        let owner = match &ty {
            Type::Struct(id, _) => Some((true, *id)),
            Type::Enum(id, _) => Some((false, *id)),
            _ => None,
        };
        if let Some((is_struct, id)) = owner {
            if let Some(&method) = self.methods.get(&(is_struct, id, name.text.clone())) {
                if !self.declarations[method].ast.has_self {
                    let type_name = &self.declarations[method].display_name;
                    return Err(Diagnostic::new(
                        name.span,
                        format!("`{}` doesn't take `self`", name.text),
                    )
                    .help(format!("call it as `{type_name}(...)`")));
                }
                let bindings = self.function_bindings(method, type_arguments, span)?;
                return self.call_function(method, bindings, Some(object_ir), arguments, hint, span);
            }
        }
        if let Type::Struct(id, struct_arguments) = &ty {
            let fields = &self.types.structs[*id].fields;
            if let Some(index) = fields.iter().position(|(known, _)| *known == name.text) {
                let field_type = self.types.field_type(*id, struct_arguments, index);
                let field = ir::ExprKind::Field(Box::new(object_ir), index);
                return self.call_value(ir::Expr::new(field, field_type), arguments, span);
            }
        }

        let has_length = matches!(ty, Type::Array(_) | Type::Map(..) | Type::String);
        if name.text == "len" && has_length {
            check_count("`len`", 0, arguments.len(), span)?;
            return Ok(ir::Expr::new(
                ir::ExprKind::ArrayLength(Box::new(object_ir)),
                Type::Int,
            ));
        }
        if name.text == "expect" && matches!(ty, Type::Optional(_) | Type::Result(_)) {
            check_count("`expect`", 1, arguments.len(), span)?;
            return self.expect_value(object_ir, &arguments[0], name.span);
        }
        for prefix in self.method_prefixes(&ty) {
            let full_name = format!("{prefix}{}", name.text);
            if let Some(&id) = self.scopes[PRELUDE].functions.get(&full_name) {
                let bindings = Bindings::new();
                return self.call_function(id, bindings, Some(object_ir), arguments, hint, span);
            }
        }
        Err(self.unknown_member(&ty, name, true))
    }

    /// `value.expect("message")` gives the value inside, or panics.
    fn expect_value(
        &mut self,
        value: ir::Expr,
        message: &ast::Expr,
        span: Span,
    ) -> Checked<ir::Expr> {
        let mut message = self.expr_as(message, &Type::String)?;
        let is_result = matches!(value.ty, Type::Result(_));
        let (Type::Optional(inner) | Type::Result(inner)) = value.ty.clone() else {
            unreachable!("the caller checks the type");
        };
        let local = self.new_local((*inner).clone());
        let bind = Box::new(ir::Pattern::Bind(local));
        let mut missing = ir::Pattern::Any;
        let present = if is_result {
            // Include why it failed.
            let reason = self.new_local(Type::String);
            missing = ir::Pattern::Error(Box::new(ir::Pattern::Bind(reason)));
            let reason = ir::Expr::new(ir::ExprKind::Local(reason), Type::String);
            let parts = vec![message, ir::Expr::string(": "), reason];
            message = ir::Expr::new(ir::ExprKind::Interpolate(parts), Type::String);
            ir::Pattern::Ok(bind)
        } else {
            ir::Pattern::Some(bind)
        };
        let arms = vec![
            ir::Arm {
                pattern: present,
                guard: None,
                body: ir::Expr::new(ir::ExprKind::Local(local), (*inner).clone()),
            },
            ir::Arm {
                pattern: missing,
                guard: None,
                body: ir::Expr::new(
                    ir::ExprKind::Panic(Box::new(message), span),
                    (*inner).clone(),
                ),
            },
        ];
        Ok(ir::Expr::new(
            ir::ExprKind::Match(Box::new(value), arms),
            (*inner).clone(),
        ))
    }

    // ----- Type arguments -----

    pub(super) fn explicit_bindings(
        &mut self,
        params: &[Rc<str>],
        arguments: &[ast::TypeExpr],
        span: Span,
    ) -> Checked<Bindings> {
        if arguments.is_empty() {
            return Ok(Bindings::new());
        }
        if arguments.len() != params.len() {
            return Err(Diagnostic::new(
                span,
                format!(
                    "expected {} type arguments, but {} given",
                    params.len(),
                    super::count_were(arguments.len())
                ),
            ));
        }
        let mut bindings = Bindings::new();
        for (param, argument) in params.iter().zip(arguments) {
            bindings.insert(param.clone(), self.type_from_ast(argument)?);
        }
        Ok(bindings)
    }

    fn function_bindings(
        &mut self,
        id: DeclarationId,
        arguments: &[ast::TypeExpr],
        span: Span,
    ) -> Checked<Bindings> {
        // Only the function's own parameters, not those of its type.
        let params = super::param_names(&self.declarations[id].ast.type_params);
        self.explicit_bindings(&params, arguments, span)
    }

    /// Checks arguments against declared types, working out type parameters
    /// along the way.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn infer_arguments(
        &mut self,
        name: &str,
        type_params: &[Rc<str>],
        mut bindings: Bindings,
        params: &[Type],
        arguments: &[ast::Expr],
        result: &Type,
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<(Bindings, Vec<ir::Expr>)> {
        check_count(&format!("`{name}`"), params.len(), arguments.len(), span)?;
        let mut checked: Vec<Option<ir::Expr>> = arguments.iter().map(|_| None).collect();

        // Closures go last: their parameter types often come from the other
        // arguments.
        let is_closure = |index: usize| matches!(arguments[index].kind, ExprKind::Closure { .. });
        let mut order: Vec<usize> = (0..arguments.len()).collect();
        order.sort_by_key(|&index| is_closure(index));

        let mut used_hint = false;
        for index in order {
            let mut ty = params[index].substitute(&bindings);
            if is_closure(index) && !used_hint && !ty.is_complete() {
                used_hint = true;
                let missing = matches!(&ty, Type::Function(inputs, _)
                    if inputs.iter().any(|input| !input.is_complete()));
                if let (true, Some(hint)) = (missing, hint) {
                    result.bind(hint, &mut bindings);
                    ty = params[index].substitute(&bindings);
                }
            }
            let argument = &arguments[index];
            let value = if ty.is_complete() {
                self.expr_as(argument, &ty)?
            } else {
                // The result type can say what an empty literal holds.
                let mut widened = bindings.clone();
                if let Some(hint) = hint {
                    result.bind(hint, &mut widened);
                }
                let value = self.expr(argument, Some(&params[index].substitute(&widened)))?;
                params[index].bind(&value.ty, &mut bindings);
                value
            };
            checked[index] = Some(value);
        }
        if let Some(hint) = hint {
            result.bind(hint, &mut bindings);
        }
        for param in type_params {
            if !bindings.contains_key(param) {
                return Err(Diagnostic::new(
                    span,
                    format!("it isn't clear what `{param}` is for `{name}`"),
                )
                .help(format!("say it directly, like `{name}<int>`, or add a type")));
            }
        }

        let mut converted = Vec::new();
        for (index, value) in checked.into_iter().enumerate() {
            let ty = params[index].substitute(&bindings);
            converted.push(self.convert(value.unwrap(), &ty, arguments[index].span)?);
        }
        Ok((bindings, converted))
    }

    fn call_function(
        &mut self,
        id: DeclarationId,
        mut bindings: Bindings,
        receiver: Option<ir::Expr>,
        arguments: &[ast::Expr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let declaration = &self.declarations[id];
        let name = declaration.ast.name.text.clone();
        let type_params = declaration.type_params.clone();
        let params = declaration.params.clone();
        let result = declaration.result.clone();

        let mut remaining = params.as_slice();
        if let Some(receiver) = &receiver {
            params[0].bind(&receiver.ty, &mut bindings);
            remaining = &params[1..];
        }
        // Built-in methods are shown without their prefix.
        let mut shown_name = name.as_str();
        if let Some(receiver) = &receiver {
            for prefix in self.method_prefixes(&receiver.ty) {
                shown_name = shown_name.strip_prefix(prefix.as_str()).unwrap_or(shown_name);
            }
        }
        let (bindings, mut checked) = self.infer_arguments(
            shown_name,
            &type_params,
            bindings,
            remaining,
            arguments,
            &result,
            hint,
            span,
        )?;
        if let Some(receiver) = receiver {
            checked.insert(0, receiver);
        }
        Ok(self.finish_call(id, &bindings, checked))
    }

    /// Builds the call once all types are known.
    fn finish_call(
        &mut self,
        id: DeclarationId,
        bindings: &Bindings,
        arguments: Vec<ir::Expr>,
    ) -> ir::Expr {
        let declaration = &self.declarations[id];
        let ty = declaration.result.substitute(bindings);
        if declaration.ast.is_extern {
            let call = ir::RuntimeCall {
                name: declaration.ast.name.text.clone(),
                arguments,
                params: declaration.params.clone(),
                result: declaration.result.clone(),
            };
            return ir::Expr::new(ir::ExprKind::CallRuntime(call), ty);
        }
        let type_arguments = declaration
            .type_params
            .iter()
            .map(|param| bindings[param].clone())
            .collect();
        if self.contexts[0].function == self.program.init {
            self.program.globals_can_be_unset = true;
        }
        let function = self.instance(id, type_arguments);
        ir::Expr::new(ir::ExprKind::Call(function, arguments), ty)
    }

    /// Calls a prelude function from code the compiler makes up itself.
    pub(super) fn call_prelude(
        &mut self,
        name: &str,
        arguments: Vec<ir::Expr>,
        result: Type,
    ) -> ir::Expr {
        let id = self.scopes[PRELUDE].functions[name];
        let mut bindings = Bindings::new();
        for (param, argument) in self.declarations[id].params.iter().zip(&arguments) {
            param.bind(&argument.ty, &mut bindings);
        }
        self.declarations[id].result.bind(&result, &mut bindings);
        self.finish_call(id, &bindings, arguments)
    }

    /// A named function used as a value.
    pub(super) fn function_value(
        &mut self,
        id: DeclarationId,
        type_arguments: &[ast::TypeExpr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<ir::Expr> {
        let mut bindings = self.function_bindings(id, type_arguments, span)?;
        let declaration = &self.declarations[id];
        let name = &declaration.ast.name.text;
        let ty = Type::function(declaration.params.clone(), declaration.result.clone());
        if let Some(hint) = hint {
            ty.bind(hint, &mut bindings);
        }
        if declaration.ast.is_extern {
            return Err(Diagnostic::new(
                span,
                format!("`{name}` can't be used as a value"),
            )
            .help(format!("wrap it: `(x) => {name}(x)`")));
        }
        let mut arguments = Vec::new();
        for param in &declaration.type_params {
            match bindings.get(param) {
                Some(ty) => arguments.push(ty.clone()),
                None => {
                    return Err(Diagnostic::new(
                        span,
                        format!("it isn't clear what `{param}` is for `{name}`"),
                    )
                    .help(format!("wrap it: `(x: int) => {name}(x)`")))
                }
            }
        }
        let ty = ty.substitute(&bindings);
        let function = self.instance(id, arguments);
        Ok(ir::Expr::new(ir::ExprKind::Function(function), ty))
    }

    // ----- Built-ins -----

    fn built_in(
        &mut self,
        name: &str,
        type_arguments: &[ast::TypeExpr],
        arguments: &[ast::Expr],
        hint: Option<&Type>,
        span: Span,
    ) -> Checked<Option<ir::Expr>> {
        let label = format!("`{name}`");
        let one = |count: usize| check_count(&label, 1, count, span);
        let inner_hint = match hint {
            Some(Type::Optional(inner) | Type::Result(inner)) => Some((**inner).clone()),
            _ => None,
        };
        let result = match name {
            "print" | "eprint" => {
                let mut parts = Vec::new();
                for (index, argument) in arguments.iter().enumerate() {
                    if index > 0 {
                        parts.push(ir::Expr::string(" "));
                    }
                    parts.push(self.printable(argument)?);
                }
                parts.push(ir::Expr::string("\n"));
                if name == "print" {
                    ir::Expr::new(ir::ExprKind::Print(parts), Type::Void)
                } else {
                    let text = ir::Expr::new(ir::ExprKind::Interpolate(parts), Type::String);
                    let call = ir::RuntimeCall {
                        name: "zolt_print_error".to_string(),
                        arguments: vec![text],
                        params: vec![Type::String],
                        result: Type::Void,
                    };
                    ir::Expr::new(ir::ExprKind::CallRuntime(call), Type::Void)
                }
            }
            "str" => {
                one(arguments.len())?;
                let value = self.printable(&arguments[0])?;
                ir::Expr::new(ir::ExprKind::Interpolate(vec![value]), Type::String)
            }
            "panic" => {
                one(arguments.len())?;
                let message = self.expr_as(&arguments[0], &Type::String)?;
                ir::Expr::new(ir::ExprKind::Panic(Box::new(message), span), Type::Never)
            }
            "assert" => self.assert(arguments, span)?,
            "error" | "err" => {
                one(arguments.len())?;
                let message = self.expr_as(&arguments[0], &Type::String)?;
                ir::Expr::new(ir::ExprKind::Error(Box::new(message)), Type::Error)
            }
            "some" => {
                one(arguments.len())?;
                let value = self.wrapped(&arguments[0], inner_hint)?;
                let ty = Type::optional(value.ty.clone());
                ir::Expr::new(ir::ExprKind::Some(Box::new(value)), ty)
            }
            "ok" => {
                let value = if arguments.is_empty() {
                    ir::Expr::void()
                } else {
                    one(arguments.len())?;
                    self.wrapped(&arguments[0], inner_hint)?
                };
                let ty = Type::result(value.ty.clone());
                ir::Expr::new(ir::ExprKind::Ok(Box::new(value)), ty)
            }
            "int" => {
                one(arguments.len())?;
                let value = self.expr(&arguments[0], None)?;
                let kind = match value.ty {
                    Type::Int => return Ok(Some(value)),
                    Type::Float => ir::ExprKind::FloatToInt(Box::new(value)),
                    Type::Bool => ir::ExprKind::BoolToInt(Box::new(value)),
                    _ => return Err(self.bad_number(&value.ty, "int", arguments[0].span)),
                };
                ir::Expr::new(kind, Type::Int)
            }
            "float" => {
                one(arguments.len())?;
                let value = self.expr(&arguments[0], None)?;
                match value.ty {
                    Type::Int | Type::Float => {
                        self.convert(value, &Type::Float, arguments[0].span)?
                    }
                    _ => return Err(self.bad_number(&value.ty, "float", arguments[0].span)),
                }
            }
            "channel" => {
                if arguments.len() > 1 {
                    one(arguments.len())?;
                }
                let ty = match (type_arguments, hint) {
                    ([ty], _) => Type::Channel(Rc::new(self.type_from_ast(ty)?)),
                    (_, Some(Type::Channel(item))) => Type::Channel(item.clone()),
                    _ => {
                        return Err(Diagnostic::new(
                            span,
                            "it isn't clear what this channel carries",
                        )
                        .help("say it, like `channel<int>()`"))
                    }
                };
                let capacity = match arguments.first() {
                    Some(capacity) => self.expr_as(capacity, &Type::Int)?,
                    None => ir::Expr::new(ir::ExprKind::Int(0), Type::Int),
                };
                let call = ir::RuntimeCall {
                    name: "zolt_channel_new".to_string(),
                    arguments: vec![capacity],
                    params: vec![Type::Int],
                    result: ty.clone(),
                };
                ir::Expr::new(ir::ExprKind::CallRuntime(call), ty)
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    fn wrapped(&mut self, argument: &ast::Expr, hint: Option<Type>) -> Checked<ir::Expr> {
        match hint {
            Some(hint) if hint.is_complete() => self.expr_as(argument, &hint),
            _ => {
                let value = self.expr(argument, None)?;
                self.require_known_type(&value.ty, argument.span)?;
                Ok(value)
            }
        }
    }

    fn bad_number(&self, ty: &Type, target: &str, span: Span) -> Diagnostic {
        let diagnostic = Diagnostic::new(
            span,
            format!("a `{}` can't be turned into `{target}`", self.show(ty)),
        );
        if *ty == Type::String {
            return diagnostic.help(format!("use `.to_{target}()`, which gives an optional"));
        }
        diagnostic
    }

    fn assert(&mut self, arguments: &[ast::Expr], span: Span) -> Checked<ir::Expr> {
        if arguments.len() != 2 {
            check_count("`assert`", 1, arguments.len(), span)?;
        }
        let mut statements = Vec::new();
        let mut condition = self.expr_as(&arguments[0], &Type::Bool)?;
        let mut parts = vec![ir::Expr::string("assertion failed")];

        if let Some(message) = arguments.get(1) {
            parts.push(ir::Expr::string(": "));
            parts.push(self.expr_as(message, &Type::String)?);
        } else if let ExprKind::Binary(BinaryOp::Equal, ..) = arguments[0].kind {
            // Keep both sides so the message can show them.
            if let ir::ExprKind::Equal(left, right) = condition.kind {
                let mut sides = Vec::new();
                for (label, side) in [("\n   left: ", left), ("\n  right: ", right)] {
                    let ty = side.ty.clone();
                    let local = self.new_local(ty.clone());
                    statements.push(ir::Stmt::Let(local, *side));
                    let value = ir::Expr::new(ir::ExprKind::Local(local), ty);
                    parts.push(ir::Expr::string(label));
                    parts.push(value.clone());
                    sides.push(Box::new(value));
                }
                let right = sides.pop().unwrap();
                let left = sides.pop().unwrap();
                condition = ir::Expr::new(ir::ExprKind::Equal(left, right), Type::Bool);
            }
        }

        let message = ir::Expr::new(ir::ExprKind::Interpolate(parts), Type::String);
        let panic = ir::Expr::new(ir::ExprKind::Panic(Box::new(message), span), Type::Never);
        let check = ir::Expr::new(
            ir::ExprKind::If(
                Box::new(condition),
                Box::new(ir::Expr::void()),
                Box::new(panic),
            ),
            Type::Void,
        );
        Ok(ir::Expr::new(
            ir::ExprKind::Block(statements, Box::new(check)),
            Type::Void,
        ))
    }
}

fn check_count(name: &str, wanted: usize, found: usize, span: Span) -> Checked<()> {
    if wanted == found {
        return Ok(());
    }
    let plural = if wanted == 1 { "argument" } else { "arguments" };
    Err(Diagnostic::new(
        span,
        format!(
            "{name} takes {wanted} {plural}, but {} given",
            super::count_were(found)
        ),
    ))
}
