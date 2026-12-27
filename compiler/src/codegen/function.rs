//! Compiling one function.

use super::{machine_type, Generator};
use crate::ast::{BinaryOp, UnaryOp};
use crate::diagnostics::Span;
use crate::ir::{self, Expr, ExprKind, FunctionId, LocalId, Pattern, Place, Stmt};
use crate::types::Type;
use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{types, Block, BlockArg, InstBuilder, MemFlagsData, TrapCode, Value};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_module::{DataId, Module};

struct Compiler<'g, 'a, 'b, M: Module> {
    generator: &'g mut Generator<'a, M>,
    function: &'a ir::Function,
    builder: FunctionBuilder<'b>,
    variables: Vec<Variable>,
    loops: Vec<Loop>,
}

#[derive(Clone, Copy)]
struct Loop {
    next: Block,
    exit: Block,
}

impl<'a, M: Module> Generator<'a, M> {
    pub(super) fn define_function(&mut self, index: FunctionId) {
        let function = &self.program.functions[index];
        let mut context = std::mem::replace(&mut self.context, self.module.make_context());
        let mut builder_context =
            std::mem::replace(&mut self.builder_context, FunctionBuilderContext::new());
        context.func.signature = self.function_signature(function);

        let builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let mut compiler = Compiler {
            generator: self,
            function,
            builder,
            variables: Vec::new(),
            loops: Vec::new(),
        };
        compiler.run();
        compiler.builder.seal_all_blocks();
        let config = compiler.generator.module.target_config();
        compiler.builder.finalize(config);

        if std::env::var("ZOLT_DUMP").is_ok_and(|name| function.name.ends_with(&name)) {
            eprintln!("; {}\n{}", function.name, context.func.display());
        }
        let id = self.functions[index];
        if let Err(error) = self.module.define_function(id, &mut context) {
            panic!("could not compile {}: {error:?}", function.name);
        }
        self.module.clear_context(&mut context);
        self.context = context;
        self.builder_context = builder_context;
    }
}

const FLAGS: MemFlagsData = MemFlagsData::trusted();

impl<M: Module> Compiler<'_, '_, '_, M> {
    fn run(&mut self) {
        let entry = self.builder.create_block();
        self.builder.append_block_params_for_function_params(entry);
        self.builder.switch_to_block(entry);
        let mut arguments = self.builder.block_params(entry).to_vec();

        for local in &self.function.locals {
            let ty = if local.boxed {
                types::I64
            } else {
                machine_type(&local.ty)
            };
            self.variables.push(self.builder.declare_var(ty));
        }

        if self.function.is_closure {
            let closure = arguments.remove(0);
            for (index, &local) in self.function.captures.iter().enumerate() {
                let info = &self.function.locals[local];
                let ty = if info.boxed {
                    types::I64
                } else {
                    machine_type(&info.ty)
                };
                let value = self.load(ty, closure, index + 1);
                self.builder.def_var(self.variables[local], value);
            }
        }
        for (&param, value) in self.function.params.iter().zip(arguments) {
            self.create_local(param, value);
        }

        self.block(&self.function.body);
        // Reached when a function ends without a `return`.
        match &self.function.result {
            Some(Type::Void) | None => {
                self.builder.ins().return_(&[]);
            }
            Some(Type::Result(inner)) if **inner == Type::Void => {
                let ok = self.generator.ok_nothing();
                let value = self.data_address(ok);
                self.builder.ins().return_(&[value]);
            }
            Some(_) => self.stop(),
        }
        if cfg!(unix) {
            self.check_stack(entry);
        }
    }

    /// Touches the stack a bit further down when a function starts. If it is
    /// about to be full, that fails here, where it is safe to give up on the
    /// task. See `on_bad_access` in the runtime.
    fn check_stack(&mut self, entry: Block) {
        const AHEAD: i32 = 32 * 1024;
        let function = &self.builder.func;
        let calls_others = function.layout.blocks().any(|block| {
            function
                .layout
                .block_insts(block)
                .any(|instruction| function.dfg.insts[instruction].opcode().is_call())
        });
        if !calls_others {
            return;
        }
        let mut cursor = FuncCursor::new(self.builder.func).at_first_insertion_point(entry);
        let stack = cursor.ins().get_stack_pointer(types::I64);
        cursor.ins().load(types::I8, MemFlagsData::new(), stack, -AHEAD);
    }

    // ----- Small helpers -----

    fn load(&mut self, ty: types::Type, object: Value, index: usize) -> Value {
        self.builder.ins().load(ty, FLAGS, object, (index * 8) as i32)
    }

    fn store(&mut self, value: Value, object: Value, index: usize) {
        self.builder.ins().store(FLAGS, value, object, (index * 8) as i32);
    }

    fn int(&mut self, value: i64) -> Value {
        self.builder.ins().iconst(types::I64, value)
    }

    fn data_address(&mut self, data: DataId) -> Value {
        let global = self
            .generator
            .module
            .declare_data_in_func(data, self.builder.func);
        self.builder.ins().symbol_value(types::I64, global)
    }

    fn string_address(&mut self, text: &str) -> Value {
        let data = self.generator.string(text);
        self.data_address(data)
    }

    fn descriptor_address(&mut self, ty: &Type) -> Value {
        let data = self.generator.descriptor(ty);
        self.data_address(data)
    }

    /// Ends the block at a point that can never be reached.
    fn stop(&mut self) {
        self.builder.ins().trap(TrapCode::unwrap_user(1));
    }

    /// Continues in a fresh block after a jump. Whatever is generated there
    /// is dropped by the optimizer.
    fn after_jump(&mut self) {
        let block = self.builder.create_block();
        self.builder.switch_to_block(block);
    }

    fn jump(&mut self, block: Block) {
        self.builder.ins().jump(block, &[]);
    }

    fn jump_with(&mut self, block: Block, value: Value) {
        self.builder.ins().jump(block, &[BlockArg::Value(value)]);
    }

    /// Any value as a plain 64-bit word.
    fn to_word(&mut self, value: Value) -> Value {
        if self.builder.func.dfg.value_type(value) == types::F64 {
            self.builder.ins().bitcast(types::I64, MemFlagsData::new(), value)
        } else {
            value
        }
    }

    fn from_word(&mut self, value: Value, ty: &Type) -> Value {
        if *ty == Type::Float {
            self.builder.ins().bitcast(types::F64, MemFlagsData::new(), value)
        } else {
            value
        }
    }

    /// A stand-in for values that are never used.
    fn dummy(&mut self, ty: &Type) -> Value {
        if *ty == Type::Float {
            self.builder.ins().f64const(0.0)
        } else {
            self.int(0)
        }
    }

    /// Calls the runtime. Params and result are given as letters: `w` for a
    /// word, `f` for a float.
    fn runtime(&mut self, name: &str, arguments: &[Value], has_result: bool) -> Value {
        let params: Vec<Type> = arguments
            .iter()
            .map(|&argument| {
                if self.builder.func.dfg.value_type(argument) == types::F64 {
                    Type::Float
                } else {
                    Type::Int
                }
            })
            .collect();
        let result = if has_result { Type::Int } else { Type::Void };
        let id = self.generator.runtime_function(name, &params, &result);
        let function = self
            .generator
            .module
            .declare_func_in_func(id, self.builder.func);
        let call = self.builder.ins().call(function, arguments);
        if has_result {
            self.builder.inst_results(call)[0]
        } else {
            self.int(0)
        }
    }

    fn allocate(&mut self, words: usize, scan: bool) -> Value {
        let size = self.int(words.max(1) as i64 * 8);
        let scan = self.int(i64::from(scan));
        self.runtime("zolt_alloc", &[size, scan], true)
    }

    fn is_pointer(&self, ty: &Type) -> bool {
        self.generator.types.is_pointer(ty)
    }

    /// Runs code that never returns when a check fails.
    fn check(&mut self, failed: Value, fail: impl FnOnce(&mut Self)) {
        let failure = self.builder.create_block();
        let success = self.builder.create_block();
        self.builder.set_cold_block(failure);
        self.builder.ins().brif(failed, failure, &[], success, &[]);
        self.builder.switch_to_block(failure);
        fail(self);
        self.stop();
        self.builder.switch_to_block(success);
    }

    fn panic_with(&mut self, message: Value, span: Span) {
        let location = self.generator.location(span);
        let location = self.data_address(location);
        self.runtime("zolt_panic", &[message, location], false);
    }

    // ----- Variables -----

    fn create_local(&mut self, local: LocalId, value: Value) {
        let info = &self.function.locals[local];
        let value = if info.boxed {
            let cell = self.allocate(1, self.is_pointer(&info.ty));
            self.store(value, cell, 0);
            cell
        } else {
            value
        };
        self.builder.def_var(self.variables[local], value);
    }

    fn read_local(&mut self, local: LocalId) -> Value {
        let info = &self.function.locals[local];
        let value = self.builder.use_var(self.variables[local]);
        if info.boxed {
            self.load(machine_type(&info.ty), value, 0)
        } else {
            value
        }
    }

    fn write_local(&mut self, local: LocalId, value: Value) {
        if self.function.locals[local].boxed {
            let cell = self.builder.use_var(self.variables[local]);
            self.store(value, cell, 0);
        } else {
            self.builder.def_var(self.variables[local], value);
        }
    }

    // ----- Statements -----

    fn block(&mut self, statements: &[Stmt]) {
        for statement in statements {
            self.statement(statement);
        }
    }

    fn statement(&mut self, statement: &Stmt) {
        match statement {
            Stmt::Let(local, value) => {
                let value = self.expr(value);
                self.create_local(*local, value);
            }
            Stmt::Assign {
                place,
                operator,
                value,
                span,
            } => self.assign(place, *operator, value, *span),
            Stmt::Expr(value) => {
                self.expr(value);
            }
            Stmt::Return(value) => self.return_statement(value.as_ref()),
            Stmt::Break => {
                let exit = self.loops.last().unwrap().exit;
                self.jump(exit);
                self.after_jump();
            }
            Stmt::Continue => {
                let next = self.loops.last().unwrap().next;
                self.jump(next);
                self.after_jump();
            }
            Stmt::While(condition, body) => {
                let head = self.builder.create_block();
                let inside = self.builder.create_block();
                let exit = self.builder.create_block();
                self.jump(head);
                self.builder.switch_to_block(head);
                self.branch(condition, inside, exit);
                self.builder.switch_to_block(inside);
                self.loop_body(body, head, exit);
                self.jump(head);
                self.builder.switch_to_block(exit);
            }
            Stmt::Loop(body) => {
                let head = self.builder.create_block();
                let exit = self.builder.create_block();
                self.jump(head);
                self.builder.switch_to_block(head);
                self.loop_body(body, head, exit);
                self.jump(head);
                self.builder.switch_to_block(exit);
            }
            Stmt::ForRange {
                variable,
                start,
                end,
                inclusive,
                body,
            } => self.for_range(*variable, start, end, *inclusive, body),
            Stmt::ForArray {
                index,
                item,
                array,
                body,
            } => self.for_array(*index, *item, array, body),
            Stmt::ForMap {
                key,
                value,
                map,
                body,
            } => self.for_map(*key, *value, map, body),
        }
    }

    fn loop_body(&mut self, body: &[Stmt], next: Block, exit: Block) {
        self.loops.push(Loop { next, exit });
        self.block(body);
        self.loops.pop();
    }

    fn return_statement(&mut self, value: Option<&Expr>) {
        let result = self.function.result.clone().unwrap_or(Type::Void);
        match value {
            Some(value) => {
                let value = self.expr(value);
                if result == Type::Void {
                    self.builder.ins().return_(&[]);
                } else {
                    self.builder.ins().return_(&[value]);
                }
            }
            None if result == Type::Void => {
                self.builder.ins().return_(&[]);
            }
            None => {
                // `return` in a function that gives `void!`.
                let ok = self.generator.ok_nothing();
                let value = self.data_address(ok);
                self.builder.ins().return_(&[value]);
            }
        }
        self.after_jump();
    }

    fn for_range(
        &mut self,
        variable: LocalId,
        start: &Expr,
        end: &Expr,
        inclusive: bool,
        body: &[Stmt],
    ) {
        let start = self.expr(start);
        let end = self.expr(end);
        let counter = self.builder.declare_var(types::I64);
        self.builder.def_var(counter, start);

        let head = self.builder.create_block();
        let inside = self.builder.create_block();
        let next = self.builder.create_block();
        let exit = self.builder.create_block();
        self.jump(head);

        self.builder.switch_to_block(head);
        let current = self.builder.use_var(counter);
        let condition = if inclusive {
            IntCC::SignedLessThanOrEqual
        } else {
            IntCC::SignedLessThan
        };
        let more = self.builder.ins().icmp(condition, current, end);
        self.builder.ins().brif(more, inside, &[], exit, &[]);

        self.builder.switch_to_block(inside);
        self.create_local(variable, current);
        self.loop_body(body, next, exit);
        self.jump(next);

        self.builder.switch_to_block(next);
        let current = self.builder.use_var(counter);
        if inclusive {
            // Stop before counting past the largest int.
            let increment = self.builder.create_block();
            let done = self.builder.ins().icmp(IntCC::Equal, current, end);
            self.builder.ins().brif(done, exit, &[], increment, &[]);
            self.builder.switch_to_block(increment);
        }
        let following = self.builder.ins().iadd_imm_s(current, 1);
        self.builder.def_var(counter, following);
        self.jump(head);
        self.builder.switch_to_block(exit);
    }

    fn for_array(&mut self, index: Option<LocalId>, item: LocalId, array: &Expr, body: &[Stmt]) {
        let array = self.expr(array);
        let counter = self.builder.declare_var(types::I64);
        let zero = self.int(0);
        self.builder.def_var(counter, zero);

        let head = self.builder.create_block();
        let inside = self.builder.create_block();
        let next = self.builder.create_block();
        let exit = self.builder.create_block();
        self.jump(head);

        // The length is read every time because the body can change it.
        self.builder.switch_to_block(head);
        let current = self.builder.use_var(counter);
        let length = self.load(types::I64, array, 0);
        let more = self
            .builder
            .ins()
            .icmp(IntCC::SignedLessThan, current, length);
        self.builder.ins().brif(more, inside, &[], exit, &[]);

        self.builder.switch_to_block(inside);
        let address = self.item_address(array, current);
        let ty = machine_type(&self.function.locals[item].ty);
        let value = self.load(ty, address, 0);
        self.create_local(item, value);
        if let Some(index) = index {
            self.create_local(index, current);
        }
        self.loop_body(body, next, exit);
        self.jump(next);

        self.builder.switch_to_block(next);
        let current = self.builder.use_var(counter);
        let following = self.builder.ins().iadd_imm_s(current, 1);
        self.builder.def_var(counter, following);
        self.jump(head);
        self.builder.switch_to_block(exit);
    }

    fn for_map(&mut self, key: LocalId, value: Option<LocalId>, map: &Expr, body: &[Stmt]) {
        let map = self.expr(map);
        let counter = self.builder.declare_var(types::I64);
        let zero = self.int(0);
        self.builder.def_var(counter, zero);
        // Changing the map can move its entries, so the loop also remembers
        // the number of the entry it is at.
        let order = self.builder.declare_var(types::I64);
        self.builder.def_var(order, zero);

        let head = self.builder.create_block();
        let inside = self.builder.create_block();
        let next = self.builder.create_block();
        let exit = self.builder.create_block();
        self.jump(head);

        self.builder.switch_to_block(head);
        let current = self.builder.use_var(counter);
        let wanted = self.builder.use_var(order);
        let position = self.runtime("zolt_map_next", &[map, current, wanted], true);
        self.builder.def_var(counter, position);
        let done = self.is_negative(position);
        self.builder.ins().brif(done, exit, &[], inside, &[]);

        self.builder.switch_to_block(inside);
        let number = self.runtime("zolt_map_order_at", &[map, position], true);
        self.builder.def_var(order, number);
        let key_word = self.runtime("zolt_map_key_at", &[map, position], true);
        let key_value = self.from_word(key_word, &self.function.locals[key].ty.clone());
        self.create_local(key, key_value);
        if let Some(value) = value {
            let word = self.runtime("zolt_map_value_at", &[map, position], true);
            let item = self.from_word(word, &self.function.locals[value].ty.clone());
            self.create_local(value, item);
        }
        self.loop_body(body, next, exit);
        self.jump(next);

        self.builder.switch_to_block(next);
        let current = self.builder.use_var(counter);
        let following = self.builder.ins().iadd_imm_s(current, 1);
        self.builder.def_var(counter, following);
        let number = self.builder.use_var(order);
        let wanted = self.builder.ins().iadd_imm_s(number, 1);
        self.builder.def_var(order, wanted);
        self.jump(head);
        self.builder.switch_to_block(exit);
    }

    fn is_negative(&mut self, value: Value) -> Value {
        let zero = self.int(0);
        self.builder.ins().icmp(IntCC::SignedLessThan, value, zero)
    }

    fn assign(&mut self, place: &Place, operator: Option<BinaryOp>, value: &Expr, span: Span) {
        let ty = value.ty.clone();
        let combine = |compiler: &mut Self, old: Value, new: Value| match operator {
            Some(operator) => compiler.arithmetic(operator, &ty, old, new, span),
            None => new,
        };
        let machine = machine_type(&ty);
        match place {
            Place::Local(local) => {
                // In `x += f()`, `x` is read before `f` runs.
                let old = if operator.is_some() {
                    self.read_local(*local)
                } else {
                    self.int(0)
                };
                let new = self.expr(value);
                let result = combine(self, old, new);
                self.write_local(*local, result);
            }
            Place::Global(id) => {
                let new = self.expr(value);
                let globals = self.data_address(self.generator.globals);
                let result = if operator.is_some() {
                    let old = self.load(machine, globals, *id);
                    combine(self, old, new)
                } else {
                    new
                };
                self.store(result, globals, *id);
            }
            Place::Field(object, index) => {
                let object = self.expr(object);
                let new = self.expr(value);
                let result = if operator.is_some() {
                    let old = self.load(machine, object, *index);
                    combine(self, old, new)
                } else {
                    new
                };
                self.store(result, object, *index);
            }
            Place::Index(array, index) => {
                let array = self.expr(array);
                let index = self.expr(index);
                let new = self.expr(value);
                // Checked last, since the value could have changed the array.
                self.check_index(array, index, span);
                let address = self.item_address(array, index);
                let result = if operator.is_some() {
                    let old = self.load(machine, address, 0);
                    let combined = combine(self, old, new);
                    // Joining strings can run the collector, but it never
                    // moves anything, so the address is still right.
                    combined
                } else {
                    new
                };
                self.store(result, address, 0);
            }
            Place::MapEntry(map, key) => {
                let map = self.expr(map);
                let key = self.expr(key);
                let new = self.expr(value);
                let key = self.to_word(key);
                let new = self.to_word(new);
                self.runtime("zolt_map_set", &[map, key, new], false);
            }
        }
    }

    // ----- Arrays -----

    fn check_index(&mut self, array: Value, index: Value, span: Span) {
        let length = self.load(types::I64, array, 0);
        // As unsigned numbers, negative indexes are too big as well.
        let bad = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, index, length);
        self.check(bad, |compiler| {
            let location = compiler.generator.location(span);
            let location = compiler.data_address(location);
            compiler.runtime("zolt_panic_index", &[index, length, location], false);
        });
    }

    fn item_address(&mut self, array: Value, index: Value) -> Value {
        let data = self.load(types::I64, array, 2);
        let offset = self.builder.ins().ishl_imm_u(index, 3);
        self.builder.ins().iadd(data, offset)
    }

    // ----- Conditions -----

    /// A condition as something `brif` accepts, skipping the conversion to a
    /// full bool where possible.
    fn condition(&mut self, expr: &Expr) -> Value {
        match &expr.kind {
            ExprKind::Binary(operator, left, right, _) if is_comparison(*operator) => {
                let left_value = self.expr(left);
                let right_value = self.expr(right);
                self.compare(*operator, &left.ty, left_value, right_value)
            }
            ExprKind::Equal(left, right) => self.equal(left, right),
            _ => self.expr(expr),
        }
    }

    fn branch(&mut self, condition: &Expr, yes: Block, no: Block) {
        match &condition.kind {
            ExprKind::Unary(UnaryOp::Not, inner) => self.branch(inner, no, yes),
            ExprKind::Binary(BinaryOp::And, left, right, _) => {
                let middle = self.builder.create_block();
                self.branch(left, middle, no);
                self.builder.switch_to_block(middle);
                self.branch(right, yes, no);
            }
            ExprKind::Binary(BinaryOp::Or, left, right, _) => {
                let middle = self.builder.create_block();
                self.branch(left, yes, middle);
                self.builder.switch_to_block(middle);
                self.branch(right, yes, no);
            }
            _ => {
                let value = self.condition(condition);
                self.builder.ins().brif(value, yes, &[], no, &[]);
            }
        }
    }

    fn compare(&mut self, operator: BinaryOp, ty: &Type, left: Value, right: Value) -> Value {
        let integer = match operator {
            BinaryOp::Less => IntCC::SignedLessThan,
            BinaryOp::LessEqual => IntCC::SignedLessThanOrEqual,
            BinaryOp::Greater => IntCC::SignedGreaterThan,
            _ => IntCC::SignedGreaterThanOrEqual,
        };
        match ty {
            Type::Float => {
                let float = match operator {
                    BinaryOp::Less => FloatCC::LessThan,
                    BinaryOp::LessEqual => FloatCC::LessThanOrEqual,
                    BinaryOp::Greater => FloatCC::GreaterThan,
                    _ => FloatCC::GreaterThanOrEqual,
                };
                self.builder.ins().fcmp(float, left, right)
            }
            Type::String => {
                let order = self.runtime("zolt_string_compare", &[left, right], true);
                let zero = self.int(0);
                self.builder.ins().icmp(integer, order, zero)
            }
            _ => self.builder.ins().icmp(integer, left, right),
        }
    }

    fn equal(&mut self, left: &Expr, right: &Expr) -> Value {
        for (side, other) in [(left, right), (right, left)] {
            if matches!(side.kind, ExprKind::None) {
                let value = self.expr(other);
                let zero = self.int(0);
                return self.builder.ins().icmp(IntCC::Equal, value, zero);
            }
        }
        let left_value = self.expr(left);
        let right_value = self.expr(right);
        self.equal_values(&left.ty, left_value, right_value)
    }

    fn equal_values(&mut self, ty: &Type, left: Value, right: Value) -> Value {
        match ty {
            Type::Float => self.builder.ins().fcmp(FloatCC::Equal, left, right),
            Type::String => self.runtime("zolt_string_equal", &[left, right], true),
            Type::Function(..) | Type::Channel(_) => {
                self.builder.ins().icmp(IntCC::Equal, left, right)
            }
            _ if !self.is_pointer(ty) => self.builder.ins().icmp(IntCC::Equal, left, right),
            _ => {
                let descriptor = self.descriptor_address(ty);
                self.runtime("zolt_equal", &[left, right, descriptor], true)
            }
        }
    }

    /// Widens the one-byte result of a comparison to a full bool.
    fn widen(&mut self, value: Value) -> Value {
        if self.builder.func.dfg.value_type(value) == types::I8 {
            self.builder.ins().uextend(types::I64, value)
        } else {
            value
        }
    }

    // ----- Expressions -----

    fn exprs(&mut self, items: &[Expr]) -> Vec<Value> {
        items.iter().map(|item| self.expr(item)).collect()
    }

    fn expr(&mut self, expr: &Expr) -> Value {
        match &expr.kind {
            ExprKind::Void => self.dummy(&expr.ty),
            ExprKind::Int(value) => self.int(*value),
            ExprKind::Float(value) => self.builder.ins().f64const(*value),
            ExprKind::Bool(value) => self.int(i64::from(*value)),
            ExprKind::Str(text) => self.string_address(text),
            ExprKind::None => self.int(0),
            ExprKind::Local(local) => self.read_local(*local),
            ExprKind::Global(id) => self.global(*id, &expr.ty),
            ExprKind::Function(function) => {
                let object = self.generator.function_value(*function);
                self.data_address(object)
            }
            ExprKind::Closure { function, captures } => self.closure(*function, captures),
            ExprKind::Call(function, arguments) => {
                let arguments = self.exprs(arguments);
                let id = self.generator.functions[*function];
                let function = self
                    .generator
                    .module
                    .declare_func_in_func(id, self.builder.func);
                let call = self.builder.ins().call(function, &arguments);
                self.call_result(call, &expr.ty)
            }
            ExprKind::CallRuntime(call) => self.call_runtime(call, &expr.ty),
            ExprKind::CallValue(callee, arguments) => {
                let Type::Function(params, result) = &callee.ty else {
                    unreachable!("only functions are called");
                };
                let closure = self.expr(callee);
                let mut values = vec![closure];
                values.extend(self.exprs(arguments));
                let signature = self.generator.value_signature(params, result);
                let signature = self.builder.import_signature(signature);
                let code = self.load(types::I64, closure, 0);
                let call = self.builder.ins().call_indirect(signature, code, &values);
                self.call_result(call, &expr.ty)
            }
            ExprKind::Struct(fields) => {
                let values = self.exprs(fields);
                let scan = fields.iter().any(|field| self.is_pointer(&field.ty));
                let object = self.allocate(values.len(), scan);
                for (index, value) in values.into_iter().enumerate() {
                    self.store(value, object, index);
                }
                object
            }
            ExprKind::Field(object, index) => {
                let object = self.expr(object);
                self.load(machine_type(&expr.ty), object, *index)
            }
            ExprKind::Variant(tag, fields) => self.variant(*tag, fields, &expr.ty),
            ExprKind::Array(items) => {
                let Type::Array(item) = &expr.ty else {
                    unreachable!("array literals have array types");
                };
                let values = self.exprs(items);
                let length = self.int(values.len() as i64);
                let scan = self.int(i64::from(self.is_pointer(item)));
                let array = self.runtime("zolt_array_new", &[length, scan], true);
                if !values.is_empty() {
                    let data = self.load(types::I64, array, 2);
                    for (index, value) in values.into_iter().enumerate() {
                        self.store(value, data, index);
                    }
                    self.store(length, array, 0);
                }
                array
            }
            // Strings, arrays and maps all start with their length.
            ExprKind::ArrayLength(object) => {
                let object = self.expr(object);
                self.load(types::I64, object, 0)
            }
            ExprKind::Index(array, index, span) => {
                let array = self.expr(array);
                let index = self.expr(index);
                self.check_index(array, index, *span);
                let address = self.item_address(array, index);
                self.load(machine_type(&expr.ty), address, 0)
            }
            ExprKind::Map(entries) => {
                let Type::Map(key_type, _) = &expr.ty else {
                    unreachable!("map literals have map types");
                };
                let descriptor = self.descriptor_address(key_type);
                let map = self.runtime("zolt_map_new", &[descriptor], true);
                for (key, value) in entries {
                    let key = self.expr(key);
                    let value = self.expr(value);
                    let key = self.to_word(key);
                    let value = self.to_word(value);
                    self.runtime("zolt_map_set", &[map, key, value], false);
                }
                map
            }
            ExprKind::MapGet(map, key) => self.map_get(map, key, &expr.ty),
            ExprKind::Unary(operator, operand) => {
                let value = self.expr(operand);
                match operator {
                    UnaryOp::Not => self.builder.ins().bxor_imm_u(value, 1),
                    UnaryOp::BitNot => self.builder.ins().bnot(value),
                    UnaryOp::Negate if operand.ty == Type::Float => self.builder.ins().fneg(value),
                    UnaryOp::Negate => self.builder.ins().ineg(value),
                }
            }
            ExprKind::Binary(operator @ (BinaryOp::And | BinaryOp::Or), left, right, _) => {
                let more = self.builder.create_block();
                let end = self.builder.create_block();
                self.builder.append_block_param(end, types::I64);
                let left = self.expr(left);
                let known = BlockArg::Value(left);
                if *operator == BinaryOp::And {
                    self.builder.ins().brif(left, more, &[], end, &[known]);
                } else {
                    self.builder.ins().brif(left, end, &[known], more, &[]);
                }
                self.builder.switch_to_block(more);
                let right = self.expr(right);
                self.jump_with(end, right);
                self.builder.switch_to_block(end);
                self.builder.block_params(end)[0]
            }
            ExprKind::Binary(operator, left, right, span) => {
                let left_value = self.expr(left);
                let right_value = self.expr(right);
                if is_comparison(*operator) {
                    let value = self.compare(*operator, &left.ty, left_value, right_value);
                    self.widen(value)
                } else {
                    self.arithmetic(*operator, &left.ty, left_value, right_value, *span)
                }
            }
            ExprKind::Equal(left, right) => {
                let value = self.equal(left, right);
                self.widen(value)
            }
            ExprKind::Interpolate(parts) => {
                self.build_text(parts);
                self.runtime("zolt_build_finish", &[], true)
            }
            ExprKind::Print(parts) => {
                self.build_text(parts);
                self.runtime("zolt_build_print", &[], false)
            }
            ExprKind::IntToFloat(inner) => {
                let value = self.expr(inner);
                self.builder.ins().fcvt_from_sint(types::F64, value)
            }
            ExprKind::FloatToInt(inner) => {
                let value = self.expr(inner);
                self.builder.ins().fcvt_to_sint_sat(types::I64, value)
            }
            ExprKind::BoolToInt(inner) => self.expr(inner),
            ExprKind::Some(inner) => {
                let value = self.expr(inner);
                self.wrap_some(value, &inner.ty)
            }
            ExprKind::Ok(inner) if inner.ty == Type::Void => {
                self.expr(inner);
                let ok = self.generator.ok_nothing();
                self.data_address(ok)
            }
            ExprKind::Ok(inner) => {
                let value = self.expr(inner);
                let object = self.allocate(2, self.is_pointer(&inner.ty));
                self.store(value, object, 1);
                object
            }
            ExprKind::Error(inner) => {
                let message = self.expr(inner);
                let object = self.allocate(2, true);
                let tag = self.int(1);
                self.store(tag, object, 0);
                self.store(message, object, 1);
                object
            }
            ExprKind::Try(inner) => {
                let value = self.expr(inner);
                let failure = self.builder.create_block();
                let success = self.builder.create_block();
                if let Type::Result(_) = inner.ty {
                    let tag = self.load(types::I64, value, 0);
                    self.builder.ins().brif(tag, failure, &[], success, &[]);
                } else {
                    self.builder.ins().brif(value, success, &[], failure, &[]);
                }
                // An error looks the same whatever the value type is, so it
                // can be returned as it is. The same goes for none.
                self.builder.switch_to_block(failure);
                self.builder.ins().return_(&[value]);
                self.builder.switch_to_block(success);
                self.unwrap(value, &inner.ty)
            }
            ExprKind::Default(value, fallback) => {
                let subject = self.expr(value);
                let present = self.builder.create_block();
                let missing = self.builder.create_block();
                let end = self.builder.create_block();
                self.builder.append_block_param(end, machine_type(&expr.ty));
                if let Type::Result(_) = value.ty {
                    let tag = self.load(types::I64, subject, 0);
                    self.builder.ins().brif(tag, missing, &[], present, &[]);
                } else {
                    self.builder.ins().brif(subject, present, &[], missing, &[]);
                }
                self.builder.switch_to_block(present);
                let inner = self.unwrap(subject, &value.ty);
                self.jump_with(end, inner);
                self.builder.switch_to_block(missing);
                let fallback = self.expr(fallback);
                self.jump_with(end, fallback);
                self.builder.switch_to_block(end);
                self.builder.block_params(end)[0]
            }
            ExprKind::If(condition, then_value, else_value) => {
                let yes = self.builder.create_block();
                let no = self.builder.create_block();
                let end = self.builder.create_block();
                self.builder.append_block_param(end, machine_type(&expr.ty));
                self.branch(condition, yes, no);
                for (block, value) in [(yes, then_value), (no, else_value)] {
                    self.builder.switch_to_block(block);
                    self.branch_value(value, &expr.ty, end);
                }
                self.builder.switch_to_block(end);
                self.builder.block_params(end)[0]
            }
            ExprKind::Match(subject, arms) => self.match_expr(subject, arms, &expr.ty),
            ExprKind::Block(statements, value) => {
                self.block(statements);
                let result = self.expr(value);
                if machine_type(&value.ty) == machine_type(&expr.ty) {
                    result
                } else {
                    self.dummy(&expr.ty)
                }
            }
            ExprKind::Panic(message, span) => {
                let message = self.expr(message);
                self.panic_with(message, *span);
                self.stop();
                self.after_jump();
                self.dummy(&expr.ty)
            }
        }
    }

    /// Finishes one branch by passing its value to the block after it.
    fn branch_value(&mut self, value: &Expr, ty: &Type, end: Block) {
        let mut result = self.expr(value);
        // Branches that never finish can have a different type.
        if machine_type(&value.ty) != machine_type(ty) {
            result = self.dummy(ty);
        }
        self.jump_with(end, result);
    }

    fn call_result(&mut self, call: cranelift_codegen::ir::Inst, ty: &Type) -> Value {
        match self.builder.inst_results(call) {
            [value] => *value,
            _ => self.dummy(ty),
        }
    }

    fn call_runtime(&mut self, call: &ir::RuntimeCall, ty: &Type) -> Value {
        let mut values = Vec::new();
        for (argument, param) in call.arguments.iter().zip(&call.params) {
            let value = self.expr(argument);
            values.push(match param {
                Type::Param(_) => self.to_word(value),
                _ => value,
            });
        }
        let id = self
            .generator
            .runtime_function(&call.name, &call.params, &call.result);
        let function = self
            .generator
            .module
            .declare_func_in_func(id, self.builder.func);
        let instruction = self.builder.ins().call(function, &values);
        let result = self.call_result(instruction, ty);
        match call.result {
            Type::Param(_) => self.from_word(result, ty),
            _ => result,
        }
    }

    fn global(&mut self, id: usize, ty: &Type) -> Value {
        let globals = self.data_address(self.generator.globals);
        let value = self.load(machine_type(ty), globals, id);
        let can_be_unset = self.generator.program.globals_can_be_unset;
        if can_be_unset && self.is_pointer(ty) && !matches!(ty, Type::Optional(_)) {
            let zero = self.int(0);
            let unset = self.builder.ins().icmp(IntCC::Equal, value, zero);
            let name = &self.generator.program.global_names[id];
            let message = format!("the global `{name}` was used before it had a value");
            self.check(unset, |compiler| {
                let message = compiler.string_address(&message);
                compiler.runtime("zolt_fail", &[message], false);
            });
        }
        value
    }

    fn closure(&mut self, function: FunctionId, captures: &[LocalId]) -> Value {
        // Shared variables are captured by passing on their cell.
        let mut values = Vec::new();
        for &local in captures {
            values.push(self.builder.use_var(self.variables[local]));
        }
        let object = self.allocate(values.len() + 1, true);
        let id = self.generator.functions[function];
        let code = self
            .generator
            .module
            .declare_func_in_func(id, self.builder.func);
        let code = self.builder.ins().func_addr(types::I64, code);
        self.store(code, object, 0);
        for (index, value) in values.into_iter().enumerate() {
            self.store(value, object, index + 1);
        }
        object
    }

    fn variant(&mut self, tag: usize, fields: &[Expr], ty: &Type) -> Value {
        if !self.is_pointer(ty) {
            return self.int(tag as i64);
        }
        if fields.is_empty() {
            let object = self.generator.empty_variant(tag);
            return self.data_address(object);
        }
        let values = self.exprs(fields);
        let scan = fields.iter().any(|field| self.is_pointer(&field.ty));
        let object = self.allocate(values.len() + 1, scan);
        let tag = self.int(tag as i64);
        self.store(tag, object, 0);
        for (index, value) in values.into_iter().enumerate() {
            self.store(value, object, index + 1);
        }
        object
    }

    fn map_get(&mut self, map: &Expr, key: &Expr, ty: &Type) -> Value {
        let Type::Optional(inner) = ty else {
            unreachable!("map lookups are optional");
        };
        let map = self.expr(map);
        let key = self.expr(key);
        let key = self.to_word(key);
        let position = self.runtime("zolt_map_find", &[map, key], true);
        let found = self.builder.create_block();
        let end = self.builder.create_block();
        self.builder.append_block_param(end, types::I64);
        let missing = self.is_negative(position);
        let none = self.int(0);
        self.builder
            .ins()
            .brif(missing, end, &[BlockArg::Value(none)], found, &[]);
        self.builder.switch_to_block(found);
        let word = self.runtime("zolt_map_value_at", &[map, position], true);
        // The word can go in a box as it is, even for floats.
        let value = self.wrap_some(word, inner);
        self.jump_with(end, value);
        self.builder.switch_to_block(end);
        self.builder.block_params(end)[0]
    }

    /// Collects text in the runtime's buffer. Every part is worked out first,
    /// because doing so could use the buffer too.
    fn build_text(&mut self, parts: &[Expr]) {
        let values = self.exprs(parts);
        for (part, value) in parts.iter().zip(values) {
            if part.ty == Type::String {
                self.runtime("zolt_build_string", &[value], false);
            } else {
                let word = self.to_word(value);
                let descriptor = self.descriptor_address(&part.ty);
                self.runtime("zolt_build_value", &[word, descriptor], false);
            }
        }
    }

    // ----- Optionals and results -----

    fn wrap_some(&mut self, value: Value, inner: &Type) -> Value {
        if !self.generator.types.is_boxed_optional(inner) {
            return value;
        }
        let object = self.allocate(1, self.is_pointer(inner));
        self.store(value, object, 0);
        object
    }

    /// The value inside an optional or result that is known to have one.
    fn unwrap(&mut self, value: Value, ty: &Type) -> Value {
        match ty {
            Type::Optional(inner) if self.generator.types.is_boxed_optional(inner) => {
                self.load(machine_type(inner), value, 0)
            }
            Type::Result(inner) => self.load(machine_type(inner), value, 1),
            _ => value,
        }
    }

    // ----- Arithmetic -----

    fn arithmetic(
        &mut self,
        operator: BinaryOp,
        ty: &Type,
        left: Value,
        right: Value,
        span: Span,
    ) -> Value {
        if *ty == Type::String {
            return self.runtime("zolt_string_concat", &[left, right], true);
        }
        if *ty == Type::Float {
            return match operator {
                BinaryOp::Add => self.builder.ins().fadd(left, right),
                BinaryOp::Sub => self.builder.ins().fsub(left, right),
                BinaryOp::Mul => self.builder.ins().fmul(left, right),
                BinaryOp::Div => self.builder.ins().fdiv(left, right),
                _ => {
                    let params = [Type::Float, Type::Float];
                    let id =
                        self.generator
                            .runtime_function("zolt_float_mod", &params, &Type::Float);
                    let function = self
                        .generator
                        .module
                        .declare_func_in_func(id, self.builder.func);
                    let call = self.builder.ins().call(function, &[left, right]);
                    self.builder.inst_results(call)[0]
                }
            };
        }
        match operator {
            BinaryOp::Add => self.builder.ins().iadd(left, right),
            BinaryOp::Sub => self.builder.ins().isub(left, right),
            BinaryOp::Mul => self.builder.ins().imul(left, right),
            BinaryOp::BitAnd => self.builder.ins().band(left, right),
            BinaryOp::BitOr => self.builder.ins().bor(left, right),
            BinaryOp::BitXor => self.builder.ins().bxor(left, right),
            BinaryOp::ShiftLeft => self.builder.ins().ishl(left, right),
            BinaryOp::ShiftRight => self.builder.ins().sshr(left, right),
            _ => self.divide(operator, left, right, span),
        }
    }

    fn divide(&mut self, operator: BinaryOp, left: Value, right: Value, span: Span) -> Value {
        let is_division = operator == BinaryOp::Div;
        let known = self.constant(right);
        if !matches!(known, Some(value) if value != 0) {
            let zero = self.int(0);
            let is_zero = self.builder.ins().icmp(IntCC::Equal, right, zero);
            self.check(is_zero, |compiler| {
                let message = compiler.string_address("division by zero");
                compiler.panic_with(message, span);
            });
        }
        let divide = |compiler: &mut Self, right: Value| {
            if is_division {
                compiler.builder.ins().sdiv(left, right)
            } else {
                compiler.builder.ins().srem(left, right)
            }
        };
        if matches!(known, Some(value) if value != -1 && value != 0) {
            return divide(self, right);
        }
        // Dividing the smallest int by -1 overflows, so -1 is handled apart.
        let minus_one = self.int(-1);
        let one = self.int(1);
        let is_minus_one = self.builder.ins().icmp(IntCC::Equal, right, minus_one);
        let safe = self.builder.ins().select(is_minus_one, one, right);
        let normal = divide(self, safe);
        let special = if is_division {
            self.builder.ins().ineg(left)
        } else {
            self.int(0)
        };
        self.builder.ins().select(is_minus_one, special, normal)
    }

    fn constant(&self, value: Value) -> Option<i64> {
        use cranelift_codegen::ir::{InstructionData, Opcode, ValueDef};
        let ValueDef::Result(instruction, _) = self.builder.func.dfg.value_def(value) else {
            return None;
        };
        match self.builder.func.dfg.insts[instruction] {
            InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } => Some(imm.bits()),
            _ => None,
        }
    }

    // ----- Matching -----

    fn match_expr(&mut self, subject: &Expr, arms: &[ir::Arm], ty: &Type) -> Value {
        let value = self.expr(subject);
        let end = self.builder.create_block();
        self.builder.append_block_param(end, machine_type(ty));

        if arms.len() > 3 && self.match_with_table(value, &subject.ty, arms, ty, end) {
            self.builder.switch_to_block(end);
            return self.builder.block_params(end)[0];
        }

        for arm in arms {
            let next = self.builder.create_block();
            self.pattern(&arm.pattern, value, &subject.ty, next);
            if let Some(guard) = &arm.guard {
                let body = self.builder.create_block();
                self.branch(guard, body, next);
                self.builder.switch_to_block(body);
            }
            self.branch_value(&arm.body, ty, end);
            self.builder.switch_to_block(next);
        }
        // The checker made sure that one of the arms matches.
        self.stop();
        self.builder.switch_to_block(end);
        self.builder.block_params(end)[0]
    }

    /// Jumps straight to the right arm when every pattern is just a number
    /// or a variant.
    fn match_with_table(
        &mut self,
        value: Value,
        subject_type: &Type,
        arms: &[ir::Arm],
        ty: &Type,
        end: Block,
    ) -> bool {
        let mut keys: Vec<Option<Vec<u128>>> = Vec::new();
        for arm in arms {
            let Some(found) = table_keys(&arm.pattern) else {
                return false;
            };
            if arm.guard.is_some() {
                return false;
            }
            keys.push(found);
        }

        let selector = if self.is_pointer(subject_type) {
            self.load(types::I64, value, 0)
        } else {
            value
        };
        let mut switch = Switch::new();
        let mut otherwise = None;
        let mut seen = std::collections::HashSet::new();
        let mut blocks = Vec::new();
        for found in &keys {
            let block = self.builder.create_block();
            blocks.push(block);
            match found {
                Some(found) => {
                    for &key in found {
                        if otherwise.is_none() && seen.insert(key) {
                            switch.set_entry(key, block);
                        }
                    }
                }
                None => {
                    otherwise.get_or_insert(block);
                }
            }
        }
        let unreachable = self.builder.create_block();
        switch.emit(&mut self.builder, selector, otherwise.unwrap_or(unreachable));
        self.builder.switch_to_block(unreachable);
        self.stop();

        for (arm, block) in arms.iter().zip(blocks) {
            self.builder.switch_to_block(block);
            match &arm.pattern {
                Pattern::Variant(tag, fields) => {
                    self.variant_fields(*tag, fields, value, subject_type, unreachable);
                }
                Pattern::Bind(local) => self.create_local(*local, value),
                _ => {}
            }
            self.branch_value(&arm.body, ty, end);
        }
        true
    }

    /// Tests a pattern, going to `fail` if it doesn't match.
    fn pattern(&mut self, pattern: &Pattern, value: Value, ty: &Type, fail: Block) {
        match pattern {
            Pattern::Any => {}
            Pattern::Bind(local) => self.create_local(*local, value),
            Pattern::Int(expected) => {
                let expected = self.int(*expected);
                let matches = self.builder.ins().icmp(IntCC::Equal, value, expected);
                self.require(matches, fail);
            }
            Pattern::Bool(expected) => {
                let expected = self.int(i64::from(*expected));
                let matches = self.builder.ins().icmp(IntCC::Equal, value, expected);
                self.require(matches, fail);
            }
            Pattern::Str(expected) => {
                let expected = self.string_address(expected);
                let matches = self.runtime("zolt_string_equal", &[value, expected], true);
                self.require(matches, fail);
            }
            Pattern::None => {
                let zero = self.int(0);
                let matches = self.builder.ins().icmp(IntCC::Equal, value, zero);
                self.require(matches, fail);
            }
            Pattern::Some(inner) => {
                self.require(value, fail);
                self.inner_pattern(inner, value, ty, fail);
            }
            Pattern::Ok(inner) => {
                let tag = self.load(types::I64, value, 0);
                let zero = self.int(0);
                let matches = self.builder.ins().icmp(IntCC::Equal, tag, zero);
                self.require(matches, fail);
                self.inner_pattern(inner, value, ty, fail);
            }
            Pattern::Error(inner) => {
                let tag = self.load(types::I64, value, 0);
                self.require(tag, fail);
                let message = self.load(types::I64, value, 1);
                self.pattern(inner, message, &Type::String, fail);
            }
            Pattern::Variant(tag, fields) => {
                let found = if self.is_pointer(ty) {
                    self.load(types::I64, value, 0)
                } else {
                    value
                };
                let expected = self.int(*tag as i64);
                let matches = self.builder.ins().icmp(IntCC::Equal, found, expected);
                self.require(matches, fail);
                self.variant_fields(*tag, fields, value, ty, fail);
            }
            Pattern::Or(options) => {
                let matched = self.builder.create_block();
                for option in options {
                    let next = self.builder.create_block();
                    self.pattern(option, value, ty, next);
                    self.jump(matched);
                    self.builder.switch_to_block(next);
                }
                self.jump(fail);
                self.builder.switch_to_block(matched);
            }
        }
    }

    fn require(&mut self, condition: Value, fail: Block) {
        let matched = self.builder.create_block();
        self.builder.ins().brif(condition, matched, &[], fail, &[]);
        self.builder.switch_to_block(matched);
    }

    fn inner_pattern(&mut self, inner: &Pattern, value: Value, ty: &Type, fail: Block) {
        let (Type::Optional(inner_type) | Type::Result(inner_type)) = ty else {
            unreachable!("only optionals and results have an inner pattern");
        };
        let unwrapped = self.unwrap(value, ty);
        self.pattern(inner, unwrapped, inner_type, fail);
    }

    fn variant_fields(
        &mut self,
        tag: usize,
        fields: &[Pattern],
        value: Value,
        ty: &Type,
        fail: Block,
    ) {
        let Type::Enum(id, arguments) = ty else {
            unreachable!("variants belong to enums");
        };
        let types = self.generator.types.variant_fields(*id, arguments, tag);
        for (index, (field, ty)) in fields.iter().zip(&types).enumerate() {
            if matches!(field, Pattern::Any) {
                continue;
            }
            let item = self.load(machine_type(ty), value, index + 1);
            self.pattern(field, item, ty, fail);
        }
    }
}

fn is_comparison(operator: BinaryOp) -> bool {
    matches!(
        operator,
        BinaryOp::Less | BinaryOp::LessEqual | BinaryOp::Greater | BinaryOp::GreaterEqual
    )
}

/// The numbers a pattern stands for, or an inner `None` if it matches
/// everything. The outer `None` means it is too complicated for a table.
#[allow(clippy::option_option)]
fn table_keys(pattern: &Pattern) -> Option<Option<Vec<u128>>> {
    match pattern {
        Pattern::Any | Pattern::Bind(_) => Some(None),
        Pattern::Int(value) => Some(Some(vec![u128::from(*value as u64)])),
        Pattern::Variant(tag, fields) => {
            let simple = fields
                .iter()
                .all(|field| matches!(field, Pattern::Any | Pattern::Bind(_)));
            simple.then(|| Some(vec![*tag as u128]))
        }
        Pattern::Or(options) => {
            let mut keys = Vec::new();
            for option in options {
                keys.extend(table_keys(option)??);
            }
            Some(Some(keys))
        }
        _ => None,
    }
}
