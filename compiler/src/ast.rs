//! The syntax tree produced by the parser.

use crate::diagnostics::Span;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub struct Name {
    pub text: String,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypeExpr {
    pub kind: TypeExprKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum TypeExprKind {
    /// `User`, `json.Value` or `Stack<int>`
    Named {
        module: Option<Name>,
        name: Name,
        arguments: Vec<TypeExpr>,
    },
    Array(Box<TypeExpr>),
    Map(Box<TypeExpr>, Box<TypeExpr>),
    Optional(Box<TypeExpr>),
    Result(Box<TypeExpr>),
    Function(Vec<TypeExpr>, Box<TypeExpr>),
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: Name,
    /// Only closures may leave the type out.
    pub ty: Option<TypeExpr>,
}

#[derive(Debug)]
pub struct Function {
    pub name: Name,
    pub type_params: Vec<Name>,
    /// Set when the first parameter is `self`.
    pub has_self: bool,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub body: Option<Block>,
    pub is_extern: bool,
}

#[derive(Debug)]
pub struct Field {
    pub name: Name,
    pub ty: TypeExpr,
    pub default: Option<Expr>,
}

#[derive(Debug)]
pub struct Struct {
    pub name: Name,
    pub type_params: Vec<Name>,
    pub fields: Vec<Field>,
    pub methods: Vec<Rc<Function>>,
}

#[derive(Debug)]
pub struct Variant {
    pub name: Name,
    pub fields: Vec<TypeExpr>,
}

#[derive(Debug)]
pub struct Enum {
    pub name: Name,
    pub type_params: Vec<Name>,
    pub variants: Vec<Variant>,
    pub methods: Vec<Rc<Function>>,
}

#[derive(Debug)]
pub struct Import {
    pub path: String,
    pub alias: Name,
    pub span: Span,
}

#[derive(Debug)]
pub struct Global {
    pub name: Name,
    pub mutable: bool,
    pub ty: Option<TypeExpr>,
    pub value: Expr,
}

#[derive(Debug)]
pub struct Test {
    pub name: String,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Default)]
pub struct Module {
    pub imports: Vec<Import>,
    pub functions: Vec<Rc<Function>>,
    pub structs: Vec<Rc<Struct>>,
    pub enums: Vec<Rc<Enum>>,
    pub globals: Vec<Rc<Global>>,
    pub tests: Vec<Rc<Test>>,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub statements: Vec<Stmt>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum StmtKind {
    Let {
        name: Name,
        mutable: bool,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    Assign {
        target: Expr,
        /// The arithmetic operator of `+=` and friends.
        operator: Option<BinaryOp>,
        value: Expr,
    },
    While {
        condition: Condition,
        body: Block,
    },
    For {
        /// `for i, x in items` has both names, `for x in items` only the second.
        first: Option<Name>,
        second: Name,
        iterable: Expr,
        body: Block,
    },
    Return(Option<Expr>),
    Break,
    Continue,
    Spawn(Expr),
    Expr(Expr),
}

/// The test of an `if` or `while`.
#[derive(Clone, Debug)]
pub enum Condition {
    Bool(Box<Expr>),
    /// `if let name = optional`
    Let(Name, Box<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    ShiftLeft,
    ShiftRight,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    And,
    Or,
    /// `a ?? b`
    Default,
}

impl BinaryOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Rem => "%",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitOr => "|",
            BinaryOp::BitXor => "^",
            BinaryOp::ShiftLeft => "<<",
            BinaryOp::ShiftRight => ">>",
            BinaryOp::Equal => "==",
            BinaryOp::NotEqual => "!=",
            BinaryOp::Less => "<",
            BinaryOp::LessEqual => "<=",
            BinaryOp::Greater => ">",
            BinaryOp::GreaterEqual => ">=",
            BinaryOp::And => "&&",
            BinaryOp::Or => "||",
            BinaryOp::Default => "??",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Negate,
    Not,
    BitNot,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum InterpolationPart {
    Text(String),
    Code(Expr),
}

#[derive(Clone, Debug)]
pub enum ClosureBody {
    Expr(Box<Expr>),
    Block(Block),
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(Vec<InterpolationPart>),
    None,
    /// A name, with explicit type arguments when written like `empty<int>`.
    Name(String, Vec<TypeExpr>),
    Array(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Struct {
        ty: TypeExpr,
        fields: Vec<(Name, Expr)>,
    },
    /// `object.name`, or `module.name<int>` with explicit type arguments.
    Field(Box<Expr>, Name, Vec<TypeExpr>),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        inclusive: bool,
    },
    Try(Box<Expr>),
    If {
        condition: Condition,
        then_block: Block,
        else_block: Option<Block>,
    },
    Match {
        subject: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    Closure {
        params: Rc<Vec<Param>>,
        body: Rc<ClosureBody>,
    },
    Block(Block),
}

#[derive(Clone, Debug)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: Block,
}

#[derive(Clone, Debug)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum PatternKind {
    Wildcard,
    Bind(Name),
    Int(i64),
    Bool(bool),
    Str(String),
    None,
    /// `circle(r)`, `Shape.circle(r)`, `some(x)`, `ok(x)` or `err(e)`
    Variant {
        name: Name,
        fields: Vec<Pattern>,
    },
    Or(Vec<Pattern>),
}
