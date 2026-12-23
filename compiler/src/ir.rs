//! The typed program that sits between checking and code generation.
//!
//! Everything is resolved here: names are numbers, generics are filled in,
//! and conversions are explicit.

use crate::ast::{BinaryOp, UnaryOp};
use crate::diagnostics::Span;
use crate::types::Type;

pub type FunctionId = usize;
pub type LocalId = usize;
pub type GlobalId = usize;

#[derive(Default)]
pub struct Program {
    pub functions: Vec<Function>,
    pub globals: Vec<Type>,
    pub global_names: Vec<String>,
    /// Sets up all globals. Runs before `main`.
    pub init: FunctionId,
    pub main: Option<FunctionId>,
    pub tests: Vec<(String, FunctionId)>,
    /// True when a global's starting value calls a function, which could then
    /// see globals that are not set yet.
    pub globals_can_be_unset: bool,
}

#[derive(Clone, Debug)]
pub struct Local {
    pub ty: Type,
    /// Used by a closure created in this function.
    pub captured: bool,
    /// Changed after it was created.
    pub assigned: bool,
    /// Lives in a heap cell shared between a function and its closures.
    pub boxed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Function {
    pub name: String,
    pub params: Vec<LocalId>,
    /// For closures: locals loaded from the closure object on entry.
    pub captures: Vec<LocalId>,
    pub is_closure: bool,
    pub locals: Vec<Local>,
    pub result: Option<Type>,
    pub body: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Let(LocalId, Expr),
    Assign {
        place: Place,
        operator: Option<BinaryOp>,
        value: Expr,
        span: Span,
    },
    While(Expr, Vec<Stmt>),
    Loop(Vec<Stmt>),
    ForRange {
        variable: LocalId,
        start: Expr,
        end: Expr,
        inclusive: bool,
        body: Vec<Stmt>,
    },
    ForArray {
        index: Option<LocalId>,
        item: LocalId,
        array: Expr,
        body: Vec<Stmt>,
    },
    ForMap {
        key: LocalId,
        value: Option<LocalId>,
        map: Expr,
        body: Vec<Stmt>,
    },
    Return(Option<Expr>),
    Break,
    Continue,
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub enum Place {
    Local(LocalId),
    Global(GlobalId),
    Field(Expr, usize),
    Index(Expr, Expr),
    MapEntry(Expr, Expr),
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: Type,
}

impl Expr {
    pub fn new(kind: ExprKind, ty: Type) -> Expr {
        Expr { kind, ty }
    }

    pub fn void() -> Expr {
        Expr::new(ExprKind::Void, Type::Void)
    }

    pub fn string(text: impl Into<String>) -> Expr {
        Expr::new(ExprKind::Str(text.into()), Type::String)
    }
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Void,
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    None,
    Local(LocalId),
    Global(GlobalId),
    /// A named function used as a value.
    Function(FunctionId),
    Closure {
        function: FunctionId,
        /// Locals of the enclosing function, in capture order.
        captures: Vec<LocalId>,
    },
    Call(FunctionId, Vec<Expr>),
    CallRuntime(RuntimeCall),
    CallValue(Box<Expr>, Vec<Expr>),
    Struct(Vec<Expr>),
    Field(Box<Expr>, usize),
    /// A variant's number and its values.
    Variant(usize, Vec<Expr>),
    Array(Vec<Expr>),
    ArrayLength(Box<Expr>),
    Index(Box<Expr>, Box<Expr>, Span),
    Map(Vec<(Expr, Expr)>),
    MapGet(Box<Expr>, Box<Expr>),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>, Span),
    /// Compares any two values of the same type.
    Equal(Box<Expr>, Box<Expr>),
    Interpolate(Vec<Expr>),
    Print(Vec<Expr>),
    IntToFloat(Box<Expr>),
    FloatToInt(Box<Expr>),
    BoolToInt(Box<Expr>),
    Some(Box<Expr>),
    Ok(Box<Expr>),
    Error(Box<Expr>),
    /// Unwraps a result or optional, returning early when there is no value.
    Try(Box<Expr>),
    /// The value of the first, or the second when there is none.
    Default(Box<Expr>, Box<Expr>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    Match(Box<Expr>, Vec<Arm>),
    Block(Vec<Stmt>, Box<Expr>),
    Panic(Box<Expr>, Span),
}

/// A call to a function in the runtime library.
#[derive(Clone, Debug)]
pub struct RuntimeCall {
    pub name: String,
    pub arguments: Vec<Expr>,
    /// Declared types. Type parameters are passed as raw 64-bit words.
    pub params: Vec<Type>,
    pub result: Type,
}

#[derive(Clone, Debug)]
pub struct Arm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
}

#[derive(Clone, Debug)]
pub enum Pattern {
    Any,
    Bind(LocalId),
    Int(i64),
    Bool(bool),
    Str(String),
    None,
    Some(Box<Pattern>),
    Ok(Box<Pattern>),
    Error(Box<Pattern>),
    Variant(usize, Vec<Pattern>),
    Or(Vec<Pattern>),
}

// ----- Walking the tree -----

impl Expr {
    /// Visits the expressions and statements directly inside this one.
    pub fn visit_children(
        &mut self,
        on_expr: &mut dyn FnMut(&mut Expr),
        on_block: &mut dyn FnMut(&mut Vec<Stmt>),
    ) {
        match &mut self.kind {
            ExprKind::Void
            | ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::Str(_)
            | ExprKind::None
            | ExprKind::Local(_)
            | ExprKind::Global(_)
            | ExprKind::Function(_)
            | ExprKind::Closure { .. } => {}
            ExprKind::Call(_, items)
            | ExprKind::Struct(items)
            | ExprKind::Variant(_, items)
            | ExprKind::Array(items)
            | ExprKind::Interpolate(items)
            | ExprKind::Print(items) => items.iter_mut().for_each(on_expr),
            ExprKind::CallRuntime(call) => call.arguments.iter_mut().for_each(on_expr),
            ExprKind::CallValue(callee, arguments) => {
                on_expr(callee);
                arguments.iter_mut().for_each(on_expr);
            }
            ExprKind::Field(inner, _)
            | ExprKind::ArrayLength(inner)
            | ExprKind::Unary(_, inner)
            | ExprKind::IntToFloat(inner)
            | ExprKind::FloatToInt(inner)
            | ExprKind::BoolToInt(inner)
            | ExprKind::Some(inner)
            | ExprKind::Ok(inner)
            | ExprKind::Error(inner)
            | ExprKind::Try(inner)
            | ExprKind::Panic(inner, _) => on_expr(inner),
            ExprKind::Index(left, right, _)
            | ExprKind::MapGet(left, right)
            | ExprKind::Binary(_, left, right, _)
            | ExprKind::Equal(left, right)
            | ExprKind::Default(left, right) => {
                on_expr(left);
                on_expr(right);
            }
            ExprKind::Map(entries) => {
                for (key, value) in entries {
                    on_expr(key);
                    on_expr(value);
                }
            }
            ExprKind::If(condition, then_value, else_value) => {
                on_expr(condition);
                on_expr(then_value);
                on_expr(else_value);
            }
            ExprKind::Match(subject, arms) => {
                on_expr(subject);
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        on_expr(guard);
                    }
                    on_expr(&mut arm.body);
                }
            }
            ExprKind::Block(statements, value) => {
                on_block(statements);
                on_expr(value);
            }
        }
    }
}

impl Stmt {
    pub fn visit_children(
        &mut self,
        on_expr: &mut dyn FnMut(&mut Expr),
        on_block: &mut dyn FnMut(&mut Vec<Stmt>),
    ) {
        match self {
            Stmt::Let(_, value) | Stmt::Expr(value) | Stmt::Return(Some(value)) => on_expr(value),
            Stmt::Return(None) | Stmt::Break | Stmt::Continue => {}
            Stmt::Assign { place, value, .. } => {
                match place {
                    Place::Local(_) | Place::Global(_) => {}
                    Place::Field(object, _) => on_expr(object),
                    Place::Index(object, index) | Place::MapEntry(object, index) => {
                        on_expr(object);
                        on_expr(index);
                    }
                }
                on_expr(value);
            }
            Stmt::While(condition, body) => {
                on_expr(condition);
                on_block(body);
            }
            Stmt::Loop(body) => on_block(body),
            Stmt::ForRange {
                start, end, body, ..
            } => {
                on_expr(start);
                on_expr(end);
                on_block(body);
            }
            Stmt::ForArray { array, body, .. } => {
                on_expr(array);
                on_block(body);
            }
            Stmt::ForMap { map, body, .. } => {
                on_expr(map);
                on_block(body);
            }
        }
    }
}
