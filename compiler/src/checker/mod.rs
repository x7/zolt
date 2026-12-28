//! Checks types and turns the syntax tree into the typed program.
//!
//! Generic functions are checked once per set of real types they are used
//! with, so the code generator never sees a type parameter.

mod calls;
mod expressions;
mod patterns;
mod statements;

use crate::ast;
use crate::diagnostics::{closest_name, Diagnostic, Span};
use crate::ir::{self, FunctionId, GlobalId, LocalId};
use crate::types::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

pub type ModuleId = usize;
type Checked<T> = Result<T, Diagnostic>;

/// The module that every other module can use without importing it.
pub const PRELUDE: ModuleId = 0;

pub struct LoadedModule {
    pub name: String,
    pub ast: ast::Module,
    /// The module each import refers to, in order.
    pub imports: Vec<ModuleId>,
    /// Part of the standard library. Only the parts used are compiled.
    pub is_library: bool,
}

/// A function as declared, before type parameters are filled in.
struct Declaration {
    module: ModuleId,
    display_name: String,
    ast: Rc<ast::Function>,
    /// Type parameters of the surrounding type, then of the function itself.
    type_params: Vec<Rc<str>>,
    params: Vec<Type>,
    result: Type,
    self_type: Option<Type>,
}

type DeclarationId = usize;

#[derive(Clone, Copy)]
enum TypeName {
    Struct(StructId),
    Enum(EnumId),
}

#[derive(Default)]
struct Scope {
    functions: HashMap<String, DeclarationId>,
    types: HashMap<String, TypeName>,
    globals: HashMap<String, GlobalId>,
    modules: HashMap<String, ModuleId>,
}

/// How many parts a type argument can have. Only code that keeps wrapping
/// types in other types gets here.
const LARGEST_TYPE: usize = 200;

struct GlobalInfo {
    module: ModuleId,
    ast: Rc<ast::Global>,
    /// Unknown until the starting value has been checked.
    ty: Option<Type>,
}

/// The function being checked. Closures push another one on top.
struct Context {
    module: ModuleId,
    function: FunctionId,
    type_arguments: Bindings,
    self_type: Option<Type>,
    locals: Vec<ir::Local>,
    scopes: Vec<Vec<Variable>>,
    /// Unknown while working out what a closure returns.
    result: Option<Type>,
    /// The loops around the current code, and whether each one has a `break`.
    loops: Vec<bool>,
    /// Pairs of outer and inner locals.
    captures: Vec<(LocalId, LocalId)>,
}

#[derive(Clone)]
struct Variable {
    name: String,
    local: LocalId,
    mutable: bool,
}

struct CaptureLink {
    outer: (FunctionId, LocalId),
    inner: (FunctionId, LocalId),
}

pub struct Checker {
    modules: Vec<LoadedModule>,
    scopes: Vec<Scope>,
    declarations: Vec<Declaration>,
    methods: HashMap<(bool, usize, String), DeclarationId>,
    struct_asts: Vec<(ModuleId, Rc<ast::Struct>)>,
    enum_asts: Vec<(ModuleId, Rc<ast::Enum>)>,
    globals: Vec<GlobalInfo>,
    pub types: TypeTable,
    pub program: ir::Program,
    instances: HashMap<(DeclarationId, Vec<Type>), FunctionId>,
    pending: VecDeque<(FunctionId, DeclarationId, Vec<Type>)>,
    contexts: Vec<Context>,
    capture_links: Vec<CaptureLink>,
    pub errors: Vec<Diagnostic>,
    seen_errors: HashSet<(Span, String)>,
}

pub fn check(
    modules: Vec<LoadedModule>,
    entry: ModuleId,
) -> Result<(ir::Program, TypeTable), Vec<Diagnostic>> {
    let mut checker = Checker {
        scopes: modules.iter().map(|_| Scope::default()).collect(),
        modules,
        declarations: Vec::new(),
        methods: HashMap::new(),
        struct_asts: Vec::new(),
        enum_asts: Vec::new(),
        globals: Vec::new(),
        types: TypeTable::default(),
        program: ir::Program::default(),
        instances: HashMap::new(),
        pending: VecDeque::new(),
        contexts: Vec::new(),
        capture_links: Vec::new(),
        errors: Vec::new(),
        seen_errors: HashSet::new(),
    };
    checker.run(entry);
    if checker.errors.is_empty() {
        Ok((checker.program, checker.types))
    } else {
        checker
            .errors
            .sort_by_key(|error| (error.span.file, error.span.start));
        Err(checker.errors)
    }
}

impl Checker {
    fn report(&mut self, diagnostic: Diagnostic) {
        if !diagnostic.silent
            && self
                .seen_errors
                .insert((diagnostic.span, diagnostic.message.clone()))
        {
            self.errors.push(diagnostic);
        }
    }

    /// Records an error and carries on, so one run can report several.
    fn recover<T>(&mut self, result: Checked<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(diagnostic) => {
                self.report(diagnostic);
                None
            }
        }
    }

    fn show(&self, ty: &Type) -> String {
        self.types.display(ty)
    }

    fn run(&mut self, entry: ModuleId) {
        self.declare_names();
        self.resolve_types();
        self.declare_functions();
        self.check_globals();

        // Check everything the user wrote, even functions that are not used.
        for id in 0..self.declarations.len() {
            let declaration = &self.declarations[id];
            let is_library = self.modules[declaration.module].is_library;
            if declaration.type_params.is_empty() && !declaration.ast.is_extern && !is_library {
                self.instance(id, Vec::new());
            }
        }
        self.find_main(entry);
        self.check_tests(entry);

        while let Some((function, declaration, arguments)) = self.pending.pop_front() {
            let has_huge_type = arguments.iter().any(|ty| ty.is_bigger_than(LARGEST_TYPE));
            if has_huge_type || self.program.functions.len() > 100_000 {
                let span = self.declarations[declaration].ast.name.span;
                self.report(Diagnostic::new(
                    span,
                    "this generic function needs endlessly many versions of itself",
                ));
                break;
            }
            self.check_instance(function, declaration, arguments);
        }
        // A function with a mistake in it has no variables to look at.
        if self.errors.is_empty() {
            self.finish_captures();
        }
    }

    // ----- Collecting declarations -----

    fn declare_names(&mut self) {
        for module in 0..self.modules.len() {
            let mut taken: HashMap<String, Span> = HashMap::new();
            let mut claim = |checker: &mut Checker, name: &ast::Name| {
                if taken.insert(name.text.clone(), name.span).is_some() {
                    checker.report(Diagnostic::new(
                        name.span,
                        format!("`{}` is already defined in this file", name.text),
                    ));
                }
            };

            for index in 0..self.modules[module].imports.len() {
                let alias = self.modules[module].ast.imports[index].alias.clone();
                claim(self, &alias);
                let target = self.modules[module].imports[index];
                self.scopes[module].modules.insert(alias.text, target);
            }
            for structure in self.modules[module].ast.structs.clone() {
                claim(self, &structure.name);
                let id = self.struct_asts.len();
                self.scopes[module]
                    .types
                    .insert(structure.name.text.clone(), TypeName::Struct(id));
                self.types.structs.push(StructInfo {
                    name: structure.name.text.clone(),
                    type_params: param_names(&structure.type_params),
                    fields: Vec::new(),
                });
                self.struct_asts.push((module, structure));
            }
            for enumeration in self.modules[module].ast.enums.clone() {
                claim(self, &enumeration.name);
                let id = self.enum_asts.len();
                self.scopes[module]
                    .types
                    .insert(enumeration.name.text.clone(), TypeName::Enum(id));
                self.types.enums.push(EnumInfo {
                    name: enumeration.name.text.clone(),
                    type_params: param_names(&enumeration.type_params),
                    variants: Vec::new(),
                });
                self.enum_asts.push((module, enumeration));
            }
            for function in self.modules[module].ast.functions.clone() {
                claim(self, &function.name);
            }
            for global in self.modules[module].ast.globals.clone() {
                claim(self, &global.name);
                let id = self.globals.len();
                self.scopes[module]
                    .globals
                    .insert(global.name.text.clone(), id);
                self.globals.push(GlobalInfo {
                    module,
                    ast: global,
                    ty: None,
                });
                self.program.globals.push(Type::Poison);
                let name = self.globals[id].ast.name.text.clone();
                self.program.global_names.push(name);
            }
        }
    }

    fn resolve_types(&mut self) {
        for id in 0..self.struct_asts.len() {
            let (module, structure) = self.struct_asts[id].clone();
            let params = self.types.structs[id].type_params.clone();
            let mut names = HashSet::new();
            for field in &structure.fields {
                if !names.insert(field.name.text.clone()) {
                    self.report(Diagnostic::new(
                        field.name.span,
                        format!("the field `{}` is listed twice", field.name.text),
                    ));
                }
                let resolved = self.resolve_type(&field.ty, module, &params);
                let ty = self.recover(resolved).unwrap_or(Type::Poison);
                self.types.structs[id]
                    .fields
                    .push((field.name.text.clone(), ty));
            }
        }
        for id in 0..self.enum_asts.len() {
            let (module, enumeration) = self.enum_asts[id].clone();
            let params = self.types.enums[id].type_params.clone();
            let mut names = HashSet::new();
            for variant in &enumeration.variants {
                if !names.insert(variant.name.text.clone()) {
                    self.report(Diagnostic::new(
                        variant.name.span,
                        format!("the variant `{}` is listed twice", variant.name.text),
                    ));
                }
                let mut fields = Vec::new();
                for field in &variant.fields {
                    let resolved = self.resolve_type(field, module, &params);
                    fields.push(self.recover(resolved).unwrap_or(Type::Poison));
                }
                self.types.enums[id]
                    .variants
                    .push((variant.name.text.clone(), fields));
            }
        }
    }

    fn declare_functions(&mut self) {
        for module in 0..self.modules.len() {
            for function in self.modules[module].ast.functions.clone() {
                let name = function.name.text.clone();
                if let Some(id) = self.declare_function(module, function, None, &[], &name) {
                    self.scopes[module].functions.insert(name, id);
                }
            }
        }
        for id in 0..self.struct_asts.len() {
            let (module, structure) = self.struct_asts[id].clone();
            let params = self.types.structs[id].type_params.clone();
            let arguments = params.iter().cloned().map(Type::Param).collect();
            let self_type = Type::Struct(id, arguments);
            self.declare_methods(module, &structure.methods, self_type, &params, (true, id));
        }
        for id in 0..self.enum_asts.len() {
            let (module, enumeration) = self.enum_asts[id].clone();
            let params = self.types.enums[id].type_params.clone();
            let arguments = params.iter().cloned().map(Type::Param).collect();
            let self_type = Type::Enum(id, arguments);
            self.declare_methods(module, &enumeration.methods, self_type, &params, (false, id));
        }
    }

    fn declare_methods(
        &mut self,
        module: ModuleId,
        methods: &[Rc<ast::Function>],
        self_type: Type,
        params: &[Rc<str>],
        owner: (bool, usize),
    ) {
        let owner_name = match owner {
            (true, id) => self.types.structs[id].name.clone(),
            (false, id) => self.types.enums[id].name.clone(),
        };
        for method in methods {
            let name = method.name.text.clone();
            let display = format!("{owner_name}.{name}");
            let declared = self.declare_function(
                module,
                method.clone(),
                Some(self_type.clone()),
                params,
                &display,
            );
            let Some(id) = declared else { continue };
            let key = (owner.0, owner.1, name);
            if self.methods.insert(key, id).is_some() {
                self.report(Diagnostic::new(
                    method.name.span,
                    format!("`{display}` is defined twice"),
                ));
            }
        }
    }

    fn declare_function(
        &mut self,
        module: ModuleId,
        function: Rc<ast::Function>,
        self_type: Option<Type>,
        outer_params: &[Rc<str>],
        display_name: &str,
    ) -> Option<DeclarationId> {
        let mut type_params = outer_params.to_vec();
        type_params.extend(param_names(&function.type_params));

        let mut params = Vec::new();
        for (index, param) in function.params.iter().enumerate() {
            let resolved = match (&param.ty, &self_type) {
                (Some(ty), _) => self.resolve_type(ty, module, &type_params),
                (None, Some(self_type)) if index == 0 => Ok(self_type.clone()),
                (None, _) => Err(Diagnostic::new(
                    param.name.span,
                    "`self` can only be the first parameter of a method",
                )),
            };
            params.push(self.recover(resolved)?);
        }
        let result = match &function.return_type {
            Some(ty) => {
                let resolved = self.resolve_type(ty, module, &type_params);
                self.recover(resolved)?
            }
            None => Type::Void,
        };
        self.declarations.push(Declaration {
            module,
            display_name: display_name.to_string(),
            ast: function,
            type_params,
            params,
            result,
            self_type,
        });
        Some(self.declarations.len() - 1)
    }

    /// Turns a written type into a real one.
    fn resolve_type(
        &self,
        ty: &ast::TypeExpr,
        module: ModuleId,
        params: &[Rc<str>],
    ) -> Checked<Type> {
        let resolve = |ty: &ast::TypeExpr| self.resolve_type(ty, module, params);
        match &ty.kind {
            ast::TypeExprKind::Array(item) => Ok(Type::array(resolve(item)?)),
            ast::TypeExprKind::Map(key, value) => {
                Ok(Type::Map(Rc::new(resolve(key)?), Rc::new(resolve(value)?)))
            }
            ast::TypeExprKind::Optional(inner) => Ok(Type::optional(resolve(inner)?)),
            ast::TypeExprKind::Result(inner) => Ok(Type::result(resolve(inner)?)),
            ast::TypeExprKind::Function(inputs, result) => {
                let inputs = inputs.iter().map(resolve).collect::<Checked<Vec<Type>>>()?;
                Ok(Type::function(inputs, resolve(result)?))
            }
            ast::TypeExprKind::Named {
                module: qualifier,
                name,
                arguments,
            } => {
                let arguments = arguments
                    .iter()
                    .map(resolve)
                    .collect::<Checked<Vec<Type>>>()?;
                self.resolve_named_type(ty.span, module, params, qualifier.as_ref(), name, arguments)
            }
        }
    }

    fn resolve_named_type(
        &self,
        span: Span,
        module: ModuleId,
        params: &[Rc<str>],
        qualifier: Option<&ast::Name>,
        name: &ast::Name,
        arguments: Vec<Type>,
    ) -> Checked<Type> {
        let expect_arguments = |count: usize| {
            if arguments.len() == count {
                return Ok(());
            }
            let plural = if count == 1 { "type" } else { "types" };
            Err(Diagnostic::new(
                span,
                format!(
                    "`{}` needs {count} {plural} in `<...>`, but {} given",
                    name.text,
                    count_were(arguments.len())
                ),
            ))
        };

        let scope = match qualifier {
            Some(qualifier) => match self.scopes[module].modules.get(&qualifier.text) {
                Some(&target) => target,
                None => {
                    return Err(Diagnostic::new(
                        qualifier.span,
                        format!("there is no module called `{}` here", qualifier.text),
                    )
                    .help(format!("add `import {}` at the top", qualifier.text)))
                }
            },
            None => {
                let builtin = match name.text.as_str() {
                    "int" => Some(Type::Int),
                    "float" => Some(Type::Float),
                    "bool" => Some(Type::Bool),
                    "string" => Some(Type::String),
                    "void" => Some(Type::Void),
                    "never" => Some(Type::Never),
                    _ => None,
                };
                if let Some(ty) = builtin {
                    expect_arguments(0)?;
                    return Ok(ty);
                }
                if name.text == "Channel" {
                    expect_arguments(1)?;
                    return Ok(Type::Channel(Rc::new(arguments[0].clone())));
                }
                if let Some(param) = params.iter().find(|param| ***param == *name.text) {
                    return Ok(Type::Param(param.clone()));
                }
                module
            }
        };

        let found = self.scopes[scope]
            .types
            .get(&name.text)
            .or_else(|| self.scopes[PRELUDE].types.get(&name.text));
        match found {
            Some(TypeName::Struct(id)) => {
                expect_arguments(self.types.structs[*id].type_params.len())?;
                Ok(Type::Struct(*id, arguments.into()))
            }
            Some(TypeName::Enum(id)) => {
                expect_arguments(self.types.enums[*id].type_params.len())?;
                Ok(Type::Enum(*id, arguments.into()))
            }
            None => {
                let mut diagnostic = Diagnostic::new(
                    name.span,
                    format!("there is no type called `{}`", name.text),
                );
                let builtins = ["int", "float", "bool", "string", "void", "never", "Channel"];
                let known = self.scopes[scope].types.keys().map(String::as_str);
                let familiar = match name.text.as_str() {
                    "number" => Some("int` or `float".to_string()),
                    "boolean" => Some("bool".to_string()),
                    "String" | "str" => Some("string".to_string()),
                    _ => closest_name(&name.text, builtins.into_iter().chain(known)),
                };
                if let Some(suggestion) = familiar {
                    diagnostic = diagnostic.help(format!("did you mean `{suggestion}`?"));
                }
                Err(diagnostic)
            }
        }
    }

    // ----- Globals, main and tests -----

    /// Builds the function that gives every global its starting value.
    fn check_globals(&mut self) {
        let init = self.new_function("init".to_string());
        self.program.init = init;
        let mut body = Vec::new();
        for id in 0..self.globals.len() {
            let module = self.globals[id].module;
            let global = self.globals[id].ast.clone();
            self.push_context(module, init, Bindings::new(), None, Some(Type::Void));
            let checked = self.check_global(module, &global);
            let context = self.contexts.pop().unwrap();

            let ty = match self.recover(checked) {
                Some(value) => {
                    let ty = value.ty.clone();
                    if context.locals.is_empty() {
                        body.push(ir::Stmt::Assign {
                            place: ir::Place::Global(id),
                            operator: None,
                            value,
                            span: global.name.span,
                        });
                    } else {
                        // It needs variables of its own, so it becomes a
                        // small function.
                        let helper = self.new_function(format!("init.{}", global.name.text));
                        self.move_captures(init, helper);
                        let function = &mut self.program.functions[helper];
                        function.locals = context.locals;
                        function.result = Some(ty.clone());
                        function.body = vec![ir::Stmt::Return(Some(value))];
                        body.push(ir::Stmt::Assign {
                            place: ir::Place::Global(id),
                            operator: None,
                            value: ir::Expr::new(ir::ExprKind::Call(helper, Vec::new()), ty.clone()),
                            span: global.name.span,
                        });
                    }
                    ty
                }
                None => Type::Poison,
            };
            self.program.globals[id] = ty.clone();
            self.globals[id].ty = Some(ty);
        }
        self.program.functions[init].body = body;
        self.program.functions[init].result = Some(Type::Void);
    }

    fn check_global(&mut self, module: ModuleId, global: &ast::Global) -> Checked<ir::Expr> {
        let value = match &global.ty {
            Some(ty) => {
                let ty = self.resolve_type(ty, module, &[])?;
                self.expr_as(&global.value, &ty)?
            }
            None => self.expr(&global.value, None)?,
        };
        self.require_known_type(&value.ty, global.value.span)?;
        Ok(value)
    }

    fn find_main(&mut self, entry: ModuleId) {
        let Some(&id) = self.scopes[entry].functions.get("main") else {
            return;
        };
        let declaration = &self.declarations[id];
        let span = declaration.ast.name.span;
        let returns_nothing =
            declaration.result == Type::Void || declaration.result == Type::result(Type::Void);
        if !declaration.params.is_empty() || !declaration.type_params.is_empty() {
            self.report(
                Diagnostic::new(span, "`main` can't take parameters")
                    .help("use `os.args()` to read command line arguments"),
            );
        } else if !returns_nothing {
            self.report(
                Diagnostic::new(span, "`main` can't return a value")
                    .help("it can return `void!` if it might fail"),
            );
        } else {
            self.program.main = Some(self.instance(id, Vec::new()));
        }
    }

    fn check_tests(&mut self, entry: ModuleId) {
        for test in self.modules[entry].ast.tests.clone() {
            let result = Type::result(Type::Void);
            let function = self.new_function(format!("test {}", test.name));
            self.push_context(entry, function, Bindings::new(), None, Some(result.clone()));
            let body = self.function_body(&test.body);
            self.finish_function(function, Vec::new(), result, body);
            self.program.tests.push((test.name.clone(), function));
        }
    }

    // ----- Functions -----

    fn new_function(&mut self, name: String) -> FunctionId {
        self.program.functions.push(ir::Function {
            name,
            ..Default::default()
        });
        self.program.functions.len() - 1
    }

    /// The compiled version of a function for some type arguments.
    fn instance(&mut self, declaration: DeclarationId, arguments: Vec<Type>) -> FunctionId {
        let key = (declaration, arguments);
        if let Some(&id) = self.instances.get(&key) {
            return id;
        }
        let info = &self.declarations[declaration];
        let module = &self.modules[info.module].name;
        let mut name = format!("{module}.{}", info.display_name);
        if !key.1.is_empty() {
            let names: Vec<String> = key.1.iter().map(|ty| self.show(ty)).collect();
            name = format!("{name}<{}>", names.join(", "));
        }
        let id = self.new_function(name);
        self.instances.insert(key.clone(), id);
        self.pending.push_back((id, key.0, key.1));
        id
    }

    fn check_instance(
        &mut self,
        function: FunctionId,
        declaration: DeclarationId,
        arguments: Vec<Type>,
    ) {
        let info = &self.declarations[declaration];
        let bindings = bind_params(&info.type_params, &arguments);
        let params: Vec<Type> = info.params.iter().map(|ty| ty.substitute(&bindings)).collect();
        let result = info.result.substitute(&bindings);
        let self_type = info.self_type.as_ref().map(|ty| ty.substitute(&bindings));
        let ast = info.ast.clone();
        let module = info.module;
        let errors_before = self.errors.len();

        self.push_context(module, function, bindings, self_type, Some(result.clone()));
        let mut param_locals = Vec::new();
        for (param, ty) in ast.params.iter().zip(params) {
            param_locals.push(self.declare(&param.name.text, ty, true));
        }
        let body_ast = ast.body.as_ref().expect("extern functions have no instances");
        let body = self.function_body(body_ast);
        self.finish_function(function, param_locals, result, body);

        // Say which types were used, since the code itself doesn't show them.
        if !arguments.is_empty() {
            let names: Vec<String> = arguments.iter().map(|ty| self.show(ty)).collect();
            let note = format!(
                "this happens when `{}` is used with {}",
                ast.name.text,
                names.join(", ")
            );
            for error in &mut self.errors[errors_before..] {
                error.help.get_or_insert_with(|| note.clone());
            }
        }
    }

    /// Checks a body and makes sure it returns when it has to.
    fn function_body(&mut self, block: &ast::Block) -> Vec<ir::Stmt> {
        let (statements, finishes) = self.block_statements(block);
        let result = self.context().result.clone();
        let needs_value = match &result {
            Some(Type::Void) | None => false,
            Some(Type::Result(inner)) => **inner != Type::Void,
            Some(_) => true,
        };
        if finishes && needs_value {
            let end = Span {
                start: block.span.end - 1,
                ..block.span
            };
            let ty = self.show(&result.unwrap());
            let message = match ty.as_str() {
                "never" => "this function says it never returns".to_string(),
                _ => format!("this function has to return `{ty}`"),
            };
            self.report(
                Diagnostic::new(end, message)
                    .label("but it can get here without returning anything"),
            );
        }
        statements
    }

    fn finish_function(
        &mut self,
        function: FunctionId,
        params: Vec<LocalId>,
        result: Type,
        body: Vec<ir::Stmt>,
    ) {
        let context = self.contexts.pop().unwrap();
        let target = &mut self.program.functions[function];
        target.params = params;
        target.captures = context.captures.iter().map(|(_, inner)| *inner).collect();
        target.locals = context.locals;
        target.result = Some(result);
        target.body = body;
    }

    fn move_captures(&mut self, from: FunctionId, to: FunctionId) {
        for link in &mut self.capture_links {
            if link.outer.0 == from {
                link.outer.0 = to;
            }
        }
    }

    /// Variables that are captured and also changed have to be shared between
    /// a function and its closures. Now that everything has been checked, it
    /// is known which ones those are.
    fn finish_captures(&mut self) {
        for function in &mut self.program.functions {
            for local in &mut function.locals {
                local.boxed = local.captured && local.assigned;
            }
        }
        // Links are created outside in, so each outer local is settled first.
        self.capture_links.sort_by_key(|link| link.inner.0);
        for link in &self.capture_links {
            let boxed = self.program.functions[link.outer.0].locals[link.outer.1].boxed;
            self.program.functions[link.inner.0].locals[link.inner.1].boxed = boxed;
        }
    }

    // ----- Contexts and variables -----

    fn push_context(
        &mut self,
        module: ModuleId,
        function: FunctionId,
        type_arguments: Bindings,
        self_type: Option<Type>,
        result: Option<Type>,
    ) {
        self.contexts.push(Context {
            module,
            function,
            type_arguments,
            self_type,
            locals: Vec::new(),
            scopes: vec![Vec::new()],
            result,
            loops: Vec::new(),
            captures: Vec::new(),
        });
    }

    fn context(&mut self) -> &mut Context {
        self.contexts.last_mut().unwrap()
    }

    fn module(&self) -> ModuleId {
        self.contexts.last().unwrap().module
    }

    fn scoped<T>(&mut self, action: impl FnOnce(&mut Self) -> T) -> T {
        self.context().scopes.push(Vec::new());
        let result = action(self);
        self.context().scopes.pop();
        result
    }

    fn new_local(&mut self, ty: Type) -> LocalId {
        let locals = &mut self.context().locals;
        locals.push(ir::Local {
            ty,
            captured: false,
            assigned: false,
            boxed: false,
        });
        locals.len() - 1
    }

    fn declare(&mut self, name: &str, ty: Type, mutable: bool) -> LocalId {
        let local = self.new_local(ty);
        self.context().scopes.last_mut().unwrap().push(Variable {
            name: name.to_string(),
            local,
            mutable,
        });
        local
    }

    /// Finds a variable, capturing it if it belongs to an outer function.
    fn lookup(&mut self, name: &str) -> Option<Variable> {
        self.lookup_at(name, self.contexts.len() - 1)
    }

    fn lookup_at(&mut self, name: &str, level: usize) -> Option<Variable> {
        let scopes = &self.contexts[level].scopes;
        let found = scopes
            .iter()
            .rev()
            .flat_map(|scope| scope.iter().rev())
            .find(|variable| variable.name == name);
        if let Some(variable) = found {
            return Some(variable.clone());
        }
        if level == 0 {
            return None;
        }

        let outer = self.lookup_at(name, level - 1)?;
        self.contexts[level - 1].locals[outer.local].captured = true;
        let ty = self.contexts[level - 1].locals[outer.local].ty.clone();
        let outer_function = self.contexts[level - 1].function;

        let context = &mut self.contexts[level];
        context.locals.push(ir::Local {
            ty,
            captured: false,
            assigned: false,
            boxed: false,
        });
        let variable = Variable {
            name: name.to_string(),
            local: context.locals.len() - 1,
            mutable: outer.mutable,
        };
        context.captures.push((outer.local, variable.local));
        context.scopes[0].push(variable.clone());
        self.capture_links.push(CaptureLink {
            outer: (outer_function, outer.local),
            inner: (context.function, variable.local),
        });
        Some(variable)
    }

    /// Notes that a variable changes, here and in the functions it came from.
    fn mark_assigned(&mut self, mut local: LocalId) {
        for context in self.contexts.iter_mut().rev() {
            context.locals[local].assigned = true;
            match context.captures.iter().find(|(_, inner)| *inner == local) {
                Some((outer, _)) => local = *outer,
                None => return,
            }
        }
    }

    fn type_from_ast(&mut self, ty: &ast::TypeExpr) -> Checked<Type> {
        let context = self.contexts.last().unwrap();
        let params: Vec<Rc<str>> = context.type_arguments.keys().cloned().collect();
        let resolved = self.resolve_type(ty, context.module, &params)?;
        Ok(resolved.substitute(&context.type_arguments))
    }

    fn require_known_type(&self, ty: &Type, span: Span) -> Checked<()> {
        if ty.is_complete() && *ty != Type::Never && *ty != Type::Void {
            return Ok(());
        }
        Err(match ty {
            Type::Poison => Diagnostic::silent(span),
            Type::Void => Diagnostic::new(span, "this doesn't produce a value"),
            Type::None => Diagnostic::new(span, "it isn't clear what type this `none` is")
                .help("add a type, like `let name: string? = none`"),
            _ => Diagnostic::new(span, "it isn't clear what type this has").help("add a type"),
        })
    }
}

fn param_names(names: &[ast::Name]) -> Vec<Rc<str>> {
    names.iter().map(|name| name.text.as_str().into()).collect()
}

fn count_were(count: usize) -> String {
    match count {
        0 => "none were".to_string(),
        1 => "1 was".to_string(),
        _ => format!("{count} were"),
    }
}
