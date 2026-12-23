//! Zolt types, and what the compiler knows about user-defined ones.

use std::collections::HashMap;
use std::rc::Rc;

pub type StructId = usize;
pub type EnumId = usize;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    Int,
    Float,
    Bool,
    String,
    Void,
    /// The type of code that never finishes, like `return` or `panic(...)`.
    Never,
    /// The type of a bare `none`, before it is known what it is missing.
    None,
    /// The type of `error("...")`, before it is known what was expected.
    Error,
    /// Something that already caused an error message.
    Poison,
    Array(Rc<Type>),
    Map(Rc<Type>, Rc<Type>),
    Optional(Rc<Type>),
    Result(Rc<Type>),
    Channel(Rc<Type>),
    Function(Rc<[Type]>, Rc<Type>),
    Struct(StructId, Rc<[Type]>),
    Enum(EnumId, Rc<[Type]>),
    /// A type parameter. Only appears in declarations; function bodies are
    /// always checked with real types filled in.
    Param(Rc<str>),
}

pub type Bindings = HashMap<Rc<str>, Type>;

impl Type {
    /// Whether a type is made of more than `limit` parts.
    pub fn is_bigger_than(&self, limit: usize) -> bool {
        let mut waiting = vec![self];
        let mut count = 0;
        while let Some(ty) = waiting.pop() {
            count += 1;
            if count > limit {
                return true;
            }
            match ty {
                Type::Array(inner)
                | Type::Optional(inner)
                | Type::Result(inner)
                | Type::Channel(inner) => waiting.push(inner),
                Type::Map(key, value) => waiting.extend([&**key, &**value]),
                Type::Function(params, result) => {
                    waiting.extend(params.iter());
                    waiting.push(result);
                }
                Type::Struct(_, arguments) | Type::Enum(_, arguments) => {
                    waiting.extend(arguments.iter());
                }
                _ => {}
            }
        }
        false
    }

    pub fn array(item: Type) -> Type {
        Type::Array(Rc::new(item))
    }

    pub fn optional(inner: Type) -> Type {
        Type::Optional(Rc::new(inner))
    }

    pub fn result(inner: Type) -> Type {
        Type::Result(Rc::new(inner))
    }

    pub fn function(params: Vec<Type>, result: Type) -> Type {
        Type::Function(params.into(), Rc::new(result))
    }

    /// Replaces type parameters with the types bound to them.
    pub fn substitute(&self, bindings: &Bindings) -> Type {
        let all = |types: &Rc<[Type]>| -> Rc<[Type]> {
            types.iter().map(|ty| ty.substitute(bindings)).collect()
        };
        let one = |ty: &Rc<Type>| Rc::new(ty.substitute(bindings));
        match self {
            Type::Param(name) => bindings.get(name).cloned().unwrap_or_else(|| self.clone()),
            Type::Array(item) => Type::Array(one(item)),
            Type::Map(key, value) => Type::Map(one(key), one(value)),
            Type::Optional(inner) => Type::Optional(one(inner)),
            Type::Result(inner) => Type::Result(one(inner)),
            Type::Channel(item) => Type::Channel(one(item)),
            Type::Function(params, result) => Type::Function(all(params), one(result)),
            Type::Struct(id, arguments) => Type::Struct(*id, all(arguments)),
            Type::Enum(id, arguments) => Type::Enum(*id, all(arguments)),
            _ => self.clone(),
        }
    }

    /// Whether every part of the type is known.
    pub fn is_complete(&self) -> bool {
        match self {
            Type::Param(_) | Type::None | Type::Error | Type::Poison => false,
            Type::Array(inner)
            | Type::Optional(inner)
            | Type::Result(inner)
            | Type::Channel(inner) => inner.is_complete(),
            Type::Map(key, value) => key.is_complete() && value.is_complete(),
            Type::Function(params, result) => {
                params.iter().all(Type::is_complete) && result.is_complete()
            }
            Type::Struct(_, arguments) | Type::Enum(_, arguments) => {
                arguments.iter().all(Type::is_complete)
            }
            _ => true,
        }
    }

    /// Works out type parameters by lining up a declared type with a real one.
    pub fn bind(&self, actual: &Type, bindings: &mut Bindings) {
        let all = |left: &Rc<[Type]>, right: &Rc<[Type]>, bindings: &mut Bindings| {
            for (left, right) in left.iter().zip(right.iter()) {
                left.bind(right, bindings);
            }
        };
        match (self, actual) {
            (Type::Param(name), _) => {
                let useful = actual.is_complete() && *actual != Type::Never;
                if useful && !bindings.contains_key(name) {
                    bindings.insert(name.clone(), actual.clone());
                }
            }
            (Type::Array(left), Type::Array(right))
            | (Type::Optional(left), Type::Optional(right))
            | (Type::Result(left), Type::Result(right))
            | (Type::Channel(left), Type::Channel(right)) => left.bind(right, bindings),
            // A plain value can be passed where an optional is wanted.
            (Type::Optional(left) | Type::Result(left), right) => left.bind(right, bindings),
            (Type::Map(left_key, left_value), Type::Map(right_key, right_value)) => {
                left_key.bind(right_key, bindings);
                left_value.bind(right_value, bindings);
            }
            (Type::Function(left, left_result), Type::Function(right, right_result)) => {
                all(left, right, bindings);
                left_result.bind(right_result, bindings);
            }
            (Type::Struct(left_id, left), Type::Struct(right_id, right)) if left_id == right_id => {
                all(left, right, bindings);
            }
            (Type::Enum(left_id, left), Type::Enum(right_id, right)) if left_id == right_id => {
                all(left, right, bindings);
            }
            _ => {}
        }
    }
}

pub struct StructInfo {
    pub name: String,
    pub type_params: Vec<Rc<str>>,
    pub fields: Vec<(String, Type)>,
}

pub struct EnumInfo {
    pub name: String,
    pub type_params: Vec<Rc<str>>,
    pub variants: Vec<(String, Vec<Type>)>,
}

impl EnumInfo {
    /// Enums whose variants carry nothing are stored as a plain number.
    pub fn is_plain(&self) -> bool {
        self.variants.iter().all(|(_, fields)| fields.is_empty())
    }
}

#[derive(Default)]
pub struct TypeTable {
    pub structs: Vec<StructInfo>,
    pub enums: Vec<EnumInfo>,
}

pub fn bind_params(names: &[Rc<str>], arguments: &[Type]) -> Bindings {
    names.iter().cloned().zip(arguments.iter().cloned()).collect()
}

impl TypeTable {
    pub fn struct_fields(&self, id: StructId, arguments: &[Type]) -> Vec<(String, Type)> {
        let info = &self.structs[id];
        let bindings = bind_params(&info.type_params, arguments);
        info.fields
            .iter()
            .map(|(name, ty)| (name.clone(), ty.substitute(&bindings)))
            .collect()
    }

    pub fn field_type(&self, id: StructId, arguments: &[Type], index: usize) -> Type {
        let info = &self.structs[id];
        let bindings = bind_params(&info.type_params, arguments);
        info.fields[index].1.substitute(&bindings)
    }

    pub fn variant_fields(&self, id: EnumId, arguments: &[Type], variant: usize) -> Vec<Type> {
        let info = &self.enums[id];
        let bindings = bind_params(&info.type_params, arguments);
        info.variants[variant]
            .1
            .iter()
            .map(|ty| ty.substitute(&bindings))
            .collect()
    }

    /// Whether values of this type are pointers to the heap.
    pub fn is_pointer(&self, ty: &Type) -> bool {
        match ty {
            Type::Int | Type::Float | Type::Bool | Type::Void | Type::Never => false,
            Type::Enum(id, _) => !self.enums[*id].is_plain(),
            _ => true,
        }
    }

    /// Optionals of plain values and of other optionals need a box, because
    /// the null pointer already means something or is a valid value.
    pub fn is_boxed_optional(&self, inner: &Type) -> bool {
        matches!(inner, Type::Optional(_)) || !self.is_pointer(inner)
    }

    pub fn display(&self, ty: &Type) -> String {
        let list = |types: &[Type]| {
            let names: Vec<String> = types.iter().map(|ty| self.display(ty)).collect();
            names.join(", ")
        };
        let named = |name: &str, arguments: &[Type]| {
            if arguments.is_empty() {
                name.to_string()
            } else {
                format!("{name}<{}>", list(arguments))
            }
        };
        let suffixed = |inner: &Type, suffix: &str| match inner {
            Type::Function(..) => format!("({}){suffix}", self.display(inner)),
            _ => format!("{}{suffix}", self.display(inner)),
        };
        match ty {
            Type::Int => "int".to_string(),
            Type::Float => "float".to_string(),
            Type::Bool => "bool".to_string(),
            Type::String => "string".to_string(),
            Type::Void => "void".to_string(),
            Type::Never => "never".to_string(),
            Type::None => "none".to_string(),
            Type::Error => "error".to_string(),
            Type::Poison => "unknown".to_string(),
            Type::Array(item) => format!("[{}]", self.display(item)),
            Type::Map(key, value) => {
                format!("{{{}: {}}}", self.display(key), self.display(value))
            }
            Type::Optional(inner) => suffixed(inner, "?"),
            Type::Result(inner) => suffixed(inner, "!"),
            Type::Channel(item) => format!("Channel<{}>", self.display(item)),
            Type::Function(params, result) if **result == Type::Void => {
                format!("fn({})", list(params))
            }
            Type::Function(params, result) => {
                format!("fn({}) -> {}", list(params), self.display(result))
            }
            Type::Struct(id, arguments) => named(&self.structs[*id].name, arguments),
            Type::Enum(id, arguments) => named(&self.enums[*id].name, arguments),
            Type::Param(name) => name.to_string(),
        }
    }
}
