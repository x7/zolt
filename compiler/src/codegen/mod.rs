//! Turns the typed program into machine code with Cranelift.

mod function;

use crate::diagnostics::{SourceMap, Span};
use crate::ir::{self, FunctionId};
use crate::types::{Type, TypeTable};
use cranelift_codegen::ir::{types, AbiParam, InstBuilder, Signature};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use std::collections::HashMap;

/// What the finished program should run.
#[derive(Clone, Copy)]
pub enum Entry {
    Main,
    Test(usize),
}

struct Generator<'a, M: Module> {
    module: M,
    program: &'a ir::Program,
    types: &'a TypeTable,
    sources: &'a SourceMap,
    functions: Vec<FuncId>,
    runtime: HashMap<String, FuncId>,
    strings: HashMap<String, DataId>,
    descriptors: HashMap<Type, DataId>,
    /// Closure objects for named functions used as values.
    function_values: HashMap<FunctionId, DataId>,
    /// Shared objects for enum variants without any values.
    empty_variants: HashMap<usize, DataId>,
    ok_nothing: Option<DataId>,
    globals: DataId,
    context: Context,
    builder_context: FunctionBuilderContext,
}

fn flags(is_pic: bool) -> settings::Flags {
    let mut builder = settings::builder();
    let verify = std::env::var_os("ZOLT_VERIFY").is_some();
    let options = [
        ("opt_level", "speed"),
        ("is_pic", if is_pic { "true" } else { "false" }),
        ("enable_verifier", if verify { "true" } else { "false" }),
        ("unwind_info", "false"),
        // Windows makes stacks grow page by page, so big frames have to touch
        // every page in order.
        ("enable_probestack", if cfg!(windows) { "true" } else { "false" }),
        ("probestack_strategy", "inline"),
    ];
    for (name, value) in options {
        builder.set(name, value).expect("valid compiler setting");
    }
    settings::Flags::new(builder)
}

/// The parts of a program compiled into memory, ready to start.
pub struct Loaded {
    pub entry: *const u8,
    pub globals: *const u8,
    pub global_count: usize,
}

/// Compiles into memory. `symbols` are the addresses of the runtime library.
pub fn compile_to_memory(
    program: &ir::Program,
    types: &TypeTable,
    sources: &SourceMap,
    entry: Entry,
    symbols: &[(&'static str, *const u8)],
) -> Loaded {
    let isa = cranelift_native::builder()
        .expect("this processor is not supported")
        .finish(flags(false))
        .expect("valid compiler settings");
    let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    for (name, address) in symbols {
        builder.symbol(*name, *address);
    }
    let mut generator = Generator::new(JITModule::new(builder), program, types, sources);
    let entry = generator.compile(entry, false);
    let globals = generator.globals;

    let mut module = generator.module;
    module.finalize_definitions().expect("code can be made executable");
    let loaded = Loaded {
        entry: module.get_finalized_function(entry),
        globals: module.get_finalized_data(globals).0,
        global_count: program.globals.len(),
    };
    // The code has to stay in memory for as long as the process runs.
    std::mem::forget(module);
    loaded
}

/// Compiles to the bytes of an object file with a C-style `main`.
pub fn compile_to_object(
    program: &ir::Program,
    types: &TypeTable,
    sources: &SourceMap,
    entry: Entry,
) -> Vec<u8> {
    let isa = cranelift_native::builder_with_options(false)
        .expect("this processor is not supported")
        // Windows adjusts addresses when it loads a program instead.
        .finish(flags(!cfg!(windows)))
        .expect("valid compiler settings");
    let builder = ObjectBuilder::new(isa, "zolt", cranelift_module::default_libcall_names())
        .expect("object files are supported here");
    let mut generator = Generator::new(ObjectModule::new(builder), program, types, sources);
    generator.compile(entry, true);
    generator
        .module
        .finish()
        .emit()
        .expect("object file can be written")
}

impl<'a, M: Module> Generator<'a, M> {
    fn new(
        mut module: M,
        program: &'a ir::Program,
        types: &'a TypeTable,
        sources: &'a SourceMap,
    ) -> Self {
        let globals = module
            .declare_data("zolt_globals", Linkage::Local, true, false)
            .unwrap();
        let mut data = DataDescription::new();
        data.define_zeroinit(program.globals.len().max(1) * 8);
        data.set_align(8);
        module.define_data(globals, &data).unwrap();

        let context = module.make_context();
        Generator {
            module,
            program,
            types,
            sources,
            functions: Vec::new(),
            runtime: HashMap::new(),
            strings: HashMap::new(),
            descriptors: HashMap::new(),
            function_values: HashMap::new(),
            empty_variants: HashMap::new(),
            ok_nothing: None,
            globals,
            context,
            builder_context: FunctionBuilderContext::new(),
        }
    }

    fn compile(&mut self, entry: Entry, add_main: bool) -> FuncId {
        for (index, function) in self.program.functions.iter().enumerate() {
            let signature = self.function_signature(function);
            // The number keeps names unique; the rest helps when profiling.
            let name = format!("{}#{index}", function.name);
            let id = self
                .module
                .declare_function(&name, Linkage::Local, &signature)
                .unwrap();
            self.functions.push(id);
        }
        for index in 0..self.program.functions.len() {
            self.define_function(index);
        }
        let entry = self.define_entry(entry);
        if add_main {
            self.define_c_main(entry);
        }
        entry
    }

    // ----- Signatures -----

    fn function_signature(&self, function: &ir::Function) -> Signature {
        let mut signature = self.module.make_signature();
        if function.is_closure {
            signature.params.push(AbiParam::new(types::I64));
        }
        for &param in &function.params {
            let ty = machine_type(&function.locals[param].ty);
            signature.params.push(AbiParam::new(ty));
        }
        if let Some(result) = &function.result {
            if *result != Type::Void {
                signature.returns.push(AbiParam::new(machine_type(result)));
            }
        }
        signature
    }

    /// The signature for calling a closure: its own object comes first.
    fn value_signature(&self, params: &[Type], result: &Type) -> Signature {
        let mut signature = self.module.make_signature();
        signature.params.push(AbiParam::new(types::I64));
        for param in params {
            signature.params.push(AbiParam::new(machine_type(param)));
        }
        if *result != Type::Void {
            signature.returns.push(AbiParam::new(machine_type(result)));
        }
        signature
    }

    fn runtime_function(&mut self, name: &str, params: &[Type], result: &Type) -> FuncId {
        if let Some(&id) = self.runtime.get(name) {
            return id;
        }
        let mut signature = self.module.make_signature();
        for param in params {
            signature.params.push(AbiParam::new(machine_type(param)));
        }
        if *result != Type::Void {
            signature.returns.push(AbiParam::new(machine_type(result)));
        }
        let id = self
            .module
            .declare_function(name, Linkage::Import, &signature)
            .unwrap();
        self.runtime.insert(name.to_string(), id);
        id
    }

    // ----- Entry points -----

    /// A function that sets up globals and then runs `main` or a test.
    fn define_entry(&mut self, entry: Entry) -> FuncId {
        let target = match entry {
            Entry::Main => self.program.main.expect("the caller checks for main"),
            Entry::Test(index) => self.program.tests[index].1,
        };
        let can_fail = !matches!(self.program.functions[target].result, Some(Type::Void));
        let failed = self.runtime_function("zolt_main_failed", &[Type::String], &Type::Void);
        let signature = self.module.make_signature();
        let id = self
            .module
            .declare_function("zolt_entry", Linkage::Local, &signature)
            .unwrap();
        let (init, target) = (self.functions[self.program.init], self.functions[target]);

        self.build(id, signature, |generator, builder| {
            let init = generator.module.declare_func_in_func(init, builder.func);
            let target = generator.module.declare_func_in_func(target, builder.func);
            let failed = generator.module.declare_func_in_func(failed, builder.func);
            builder.ins().call(init, &[]);
            let call = builder.ins().call(target, &[]);
            if can_fail {
                let result = builder.inst_results(call)[0];
                let flags = cranelift_codegen::ir::MemFlagsData::trusted();
                let tag = builder.ins().load(types::I64, flags, result, 0);
                let failure = builder.create_block();
                let success = builder.create_block();
                builder.ins().brif(tag, failure, &[], success, &[]);
                builder.switch_to_block(failure);
                let message = builder.ins().load(types::I64, flags, result, 8);
                builder.ins().call(failed, &[message]);
                builder.ins().jump(success, &[]);
                builder.switch_to_block(success);
            }
            builder.ins().return_(&[]);
        });
        id
    }

    fn define_c_main(&mut self, entry: FuncId) {
        let start = self.runtime_function(
            "zolt_start",
            &[Type::Int, Type::Int, Type::Int],
            &Type::Void,
        );
        let mut signature = self.module.make_signature();
        signature.params.push(AbiParam::new(types::I32));
        signature.params.push(AbiParam::new(types::I64));
        signature.returns.push(AbiParam::new(types::I32));
        let id = self
            .module
            .declare_function("main", Linkage::Export, &signature)
            .unwrap();
        let global_count = self.program.globals.len() as i64;
        self.build(id, signature, |generator, builder| {
            let entry = generator.module.declare_func_in_func(entry, builder.func);
            let start = generator.module.declare_func_in_func(start, builder.func);
            let globals = generator
                .module
                .declare_data_in_func(generator.globals, builder.func);
            let entry = builder.ins().func_addr(types::I64, entry);
            let globals = builder.ins().symbol_value(types::I64, globals);
            let count = builder.ins().iconst(types::I64, global_count);
            builder.ins().call(start, &[entry, globals, count]);
            let zero = builder.ins().iconst(types::I32, 0);
            builder.ins().return_(&[zero]);
        });
    }

    /// Defines a small helper function.
    fn build(
        &mut self,
        id: FuncId,
        signature: Signature,
        body: impl FnOnce(&mut Self, &mut FunctionBuilder),
    ) {
        let mut context = self.module.make_context();
        context.func.signature = signature;
        let mut builder_context = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let block = builder.create_block();
        builder.append_block_params_for_function_params(block);
        builder.switch_to_block(block);
        body(self, &mut builder);
        builder.seal_all_blocks();
        builder.finalize(self.module.target_config());
        self.module.define_function(id, &mut context).unwrap();
    }

    // ----- Static data -----

    fn new_data(&mut self) -> DataId {
        self.module.declare_anonymous_data(false, false).unwrap()
    }

    /// Defines data made of 64-bit words, some of which are addresses.
    fn define_words(&mut self, id: DataId, words: &[Word]) {
        let mut bytes = Vec::with_capacity(words.len() * 8);
        for word in words {
            let number = match word {
                Word::Number(number) => *number,
                _ => 0,
            };
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        let mut data = DataDescription::new();
        data.define(bytes.into_boxed_slice());
        data.set_align(8);
        for (index, word) in words.iter().enumerate() {
            let offset = (index * 8) as u32;
            match word {
                Word::Number(_) => {}
                Word::Data(target) => {
                    let target = self.module.declare_data_in_data(*target, &mut data);
                    data.write_data_addr(offset, target, 0);
                }
                Word::Function(target) => {
                    let target = self.module.declare_func_in_data(*target, &mut data);
                    data.write_function_addr(offset, target);
                }
            }
        }
        self.module.define_data(id, &data).unwrap();
    }

    fn string(&mut self, text: &str) -> DataId {
        if let Some(&id) = self.strings.get(text) {
            return id;
        }
        let id = self.new_data();
        let mut bytes = (text.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(text.as_bytes());
        let mut data = DataDescription::new();
        data.define(bytes.into_boxed_slice());
        data.set_align(8);
        self.module.define_data(id, &data).unwrap();
        self.strings.insert(text.to_string(), id);
        id
    }

    fn location(&mut self, span: Span) -> DataId {
        let text = self.sources.describe(span);
        self.string(&text)
    }

    fn empty_variant(&mut self, tag: usize) -> DataId {
        if let Some(&id) = self.empty_variants.get(&tag) {
            return id;
        }
        let id = self.new_data();
        self.define_words(id, &[Word::Number(tag as u64)]);
        self.empty_variants.insert(tag, id);
        id
    }

    fn ok_nothing(&mut self) -> DataId {
        if let Some(id) = self.ok_nothing {
            return id;
        }
        let id = self.new_data();
        self.define_words(id, &[Word::Number(0), Word::Number(0)]);
        self.ok_nothing = Some(id);
        id
    }

    /// The run-time description of a type. See `values.rs` in the runtime for
    /// the layout.
    fn descriptor(&mut self, ty: &Type) -> DataId {
        if let Some(&id) = self.descriptors.get(ty) {
            return id;
        }
        let id = self.new_data();
        // Recorded first because types can contain themselves.
        self.descriptors.insert(ty.clone(), id);

        let words = match ty {
            Type::Int => vec![Word::Number(0)],
            Type::Float => vec![Word::Number(1)],
            Type::Bool => vec![Word::Number(2)],
            Type::String => vec![Word::Number(3)],
            Type::Array(item) => {
                vec![Word::Number(4), Word::Data(self.descriptor(item))]
            }
            Type::Map(key, value) => vec![
                Word::Number(5),
                Word::Data(self.descriptor(key)),
                Word::Data(self.descriptor(value)),
            ],
            Type::Optional(inner) => vec![
                Word::Number(6),
                Word::Data(self.descriptor(inner)),
                Word::Number(u64::from(self.types.is_boxed_optional(inner))),
            ],
            Type::Result(inner) => {
                vec![Word::Number(7), Word::Data(self.descriptor(inner))]
            }
            Type::Struct(struct_id, arguments) => {
                let fields = self.types.struct_fields(*struct_id, arguments);
                let name = self.types.structs[*struct_id].name.clone();
                let mut words = vec![
                    Word::Number(8),
                    Word::Data(self.string(&name)),
                    Word::Number(fields.len() as u64),
                ];
                for (name, ty) in fields {
                    words.push(Word::Data(self.string(&name)));
                    words.push(Word::Data(self.descriptor(&ty)));
                }
                words
            }
            Type::Enum(enum_id, arguments) => {
                let info = &self.types.enums[*enum_id];
                let name = info.name.clone();
                let is_plain = info.is_plain();
                let variants: Vec<String> =
                    info.variants.iter().map(|(name, _)| name.clone()).collect();
                let mut words = vec![
                    Word::Number(9),
                    Word::Data(self.string(&name)),
                    Word::Number(u64::from(is_plain)),
                    Word::Number(variants.len() as u64),
                ];
                for (index, name) in variants.iter().enumerate() {
                    let fields = self.types.variant_fields(*enum_id, arguments, index);
                    let mut variant = vec![
                        Word::Data(self.string(name)),
                        Word::Number(fields.len() as u64),
                    ];
                    for field in &fields {
                        variant.push(Word::Data(self.descriptor(field)));
                    }
                    let variant_id = self.new_data();
                    self.define_words(variant_id, &variant);
                    words.push(Word::Data(variant_id));
                }
                words
            }
            Type::Function(..) => vec![Word::Number(10)],
            Type::Channel(_) => vec![Word::Number(11)],
            _ => vec![Word::Number(12)],
        };
        self.define_words(id, &words);
        id
    }

    /// A closure object for a named function, plus the small function that
    /// drops the unused closure argument.
    fn function_value(&mut self, function: FunctionId) -> DataId {
        if let Some(&id) = self.function_values.get(&function) {
            return id;
        }
        let info = &self.program.functions[function];
        let params: Vec<Type> = info
            .params
            .iter()
            .map(|&param| info.locals[param].ty.clone())
            .collect();
        let result = info.result.clone().unwrap_or(Type::Void);
        let signature = self.value_signature(&params, &result);
        let name = format!("{} value#{function}", info.name);
        let adapter = self
            .module
            .declare_function(&name, Linkage::Local, &signature)
            .unwrap();
        let target = self.functions[function];
        self.build(adapter, signature, |generator, builder| {
            let target = generator.module.declare_func_in_func(target, builder.func);
            let block = builder.current_block().unwrap();
            let arguments = builder.block_params(block)[1..].to_vec();
            let call = builder.ins().call(target, &arguments);
            let results = builder.inst_results(call).to_vec();
            builder.ins().return_(&results);
        });
        let id = self.new_data();
        self.define_words(id, &[Word::Function(adapter)]);
        self.function_values.insert(function, id);
        id
    }
}

enum Word {
    Number(u64),
    Data(DataId),
    Function(FuncId),
}

fn machine_type(ty: &Type) -> types::Type {
    match ty {
        Type::Float => types::F64,
        _ => types::I64,
    }
}
