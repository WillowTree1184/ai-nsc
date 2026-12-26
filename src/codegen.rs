//! LLVM IR generation with inkwell.
//!
//! Consumes the AST plus semantic information (types, resolutions, layouts) and
//! produces verified textual LLVM IR. `clang` then assembles and links it.
//!
//! Lowered today: functions/recursion, locals/globals, basic types, arithmetic,
//! comparisons, logical operators, control flow, calls, fixed arrays, string
//! literals, enumerations and structures (value layout, field access).
//! Constructs that are not lowered yet are rejected by semantic analysis first.

use std::collections::HashMap;

use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::Module;
use inkwell::types::{
    BasicMetadataTypeEnum, BasicType, BasicTypeEnum, FunctionType, IntType, StructType,
};
use inkwell::values::{
    BasicMetadataValueEnum, BasicValueEnum, CallSiteValue, FunctionValue, GlobalValue, IntValue,
    PointerValue, ValueKind,
};
use inkwell::{AddressSpace, FloatPredicate, InlineAsmDialect, IntPredicate};

use crate::ast::{
    ArrayElement, AssemblyDirection, AssemblySegment, AssemblyStmt, Ast, BinaryExpr, BinaryOp,
    CallExpr, CastExpr, CoalescingAlternative, ConditionalExpr, ForStmt, ForTarget, IndexExpr,
    Initializer, IsExpr, IsTarget, MatchStmt, NodeId, NodeKind, Pattern, SetStmt, UnaryExpr,
    UnaryOp,
};
use crate::literal;
use crate::sema::types::{Type, TypeId};
use crate::sema::{
    CaptureSource, ForIteratorInfo, MatchPatternInfo, ParameterInfo, Resolution, SemaResult,
    Storage, TypeDefKind,
};

/// Name of the module used by the workspace smoke test.
pub const SMOKE_MODULE_NAME: &str = "ainsc_smoke";

/// Builds the minimal module `int answer() { return 42; }`.
#[must_use]
pub fn answer_module<'ctx>(context: &'ctx Context) -> Module<'ctx> {
    let module = context.create_module(SMOKE_MODULE_NAME);
    let builder = context.create_builder();
    let i32_type = context.i32_type();
    let function_type = i32_type.fn_type(&[], false);
    let function = module.add_function("answer", function_type, None);
    let entry = context.append_basic_block(function, "entry");
    builder.position_at_end(entry);
    builder
        .build_return(Some(&i32_type.const_int(42, false)))
        .expect("building a return instruction cannot fail");
    module
}

/// Options for IR generation.
#[derive(Clone, Debug, Default)]
pub struct CodegenOptions {
    /// Optimization level requested by the user (applied by `clang`).
    pub optimization_level: u8,
    /// Target triple to compile for; `None` keeps LLVM's host default.
    pub target: Option<String>,
    /// Whether to emit the program entry launcher (host executables need it;
    /// compile-time JIT modules do not).
    pub emit_launcher: bool,
}

/// Configures the module's target triple and data layout for a target triple
/// (§13, §14). This build supports x86 and aarch64 code generation.
fn configure_module_target(module: &Module<'_>, triple_text: &str) -> Result<(), String> {
    use inkwell::targets::{CodeModel, InitializationConfig, RelocMode, Target, TargetTriple};
    // LLVM 18 on this host rejects the `-uefi` triples because the driver and
    // backend data layouts disagree. UEFI x86_64 uses the Windows x64 ABI and
    // COFF objects, so configure the module for the Windows MSVC backend; the
    // driver links the resulting object as an EFI application.
    let triple_text = if triple_text.ends_with("-uefi") {
        if !triple_text.starts_with("x86_64") {
            return Err(format!(
                "UEFI target support is limited to x86_64 in this build (requested '{triple_text}')"
            ));
        }
        "x86_64-pc-windows-msvc"
    } else {
        triple_text
    };
    let architecture = triple_text.split('-').next().unwrap_or("");
    match architecture {
        "x86_64" | "x86_64h" | "i686" => {
            Target::initialize_x86(&InitializationConfig::default());
        }
        "arm" | "armv7" | "armv7a" | "armv6" => {
            Target::initialize_arm(&InitializationConfig::default());
        }
        "aarch64" | "arm64" => {
            Target::initialize_aarch64(&InitializationConfig::default());
        }
        "riscv64" => {
            Target::initialize_riscv(&InitializationConfig::default());
        }
        other => {
            return Err(format!(
                "unsupported target architecture '{other}': this build supports x86 (64/32), aarch64, arm32 and riscv64"
            ));
        }
    }
    let triple = TargetTriple::create(triple_text);
    let target = Target::from_triple(&triple)
        .map_err(|error| format!("unknown target triple '{triple_text}': {error}"))?;
    let machine = target
        .create_target_machine(
            &triple,
            "generic",
            "",
            inkwell::OptimizationLevel::None,
            RelocMode::Default,
            CodeModel::Default,
        )
        .ok_or_else(|| format!("cannot create a target machine for '{triple_text}'"))?;
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    Ok(())
}

/// Generates textual LLVM IR for a program.
///
/// # Errors
///
/// Returns a message when a construct cannot be lowered or the module fails
/// LLVM's verifier.
pub fn generate(ast: &Ast, sema: &SemaResult, options: &CodegenOptions) -> Result<String, String> {
    let context = Context::create();
    let module = generate_module(&context, ast, sema, options)?;
    Ok(module.print_to_string().to_string())
}

/// Builds an LLVM module for a program, allowing callers (such as the JIT-based
/// compile-time executor) to reuse the generated module directly.
pub fn generate_module<'ctx>(
    context: &'ctx Context,
    ast: &Ast,
    sema: &SemaResult,
    options: &CodegenOptions,
) -> Result<Module<'ctx>, String> {
    let module = context.create_module("novasharp");
    if let Some(triple) = &options.target {
        configure_module_target(&module, triple)?;
    }
    let builder = context.create_builder();
    let mut generator = Generator {
        context,
        module,
        builder,
        ast,
        sema,
        options,
        functions: HashMap::new(),
        globals: HashMap::new(),
        local_slots: HashMap::new(),
        struct_types: HashMap::new(),
        loops: Vec::new(),
        current_function: 0,
        current_return: None,
        current_this_slot: None,
        launcher_initializers: Vec::new(),
        malloc_fn: None,
        free_fn: None,
        exit_fn: None,
        typeinfo_globals: HashMap::new(),
        vtable_globals: HashMap::new(),
        interface_tables: HashMap::new(),
        trap_stack: Vec::new(),
        type_key_globals: HashMap::new(),
        closure_globals: HashMap::new(),
        default_allocator_instance: None,
        default_allocator_class: None,
        current_function_verbatim: false,
        verbatim_expression_depth: 0,
        current_env_slot: None,
        builtin_exceptions: HashMap::new(),
        literal_globals: HashMap::new(),
    };
    generator.run()?;
    if let Err(message) = generator.module.verify() {
        return Err(format!("generated invalid LLVM IR: {message}"));
    }
    Ok(generator.module)
}

/// One argument passed to an external function executed at compile time.
#[derive(Clone, Debug)]
pub enum JitExternalArgument {
    /// Integer value with the declared byte width and signedness.
    Integer {
        /// Value as a 128-bit integer (truncated to the declared width).
        value: i128,
        /// Declared byte width.
        bytes: u8,
        /// Whether the value is signed.
        signed: bool,
    },
    /// Floating-point value.
    Float {
        /// Value.
        value: f64,
        /// Declared byte width (4 or 8).
        bytes: u8,
    },
    /// Raw byte string (already NUL-terminated by the caller when needed).
    Bytes(Vec<u8>),
}

thread_local! {
    /// Compiled compile-time external-call trampolines, kept alive for the
    /// compiler process. The key includes the symbol and the constant arguments,
    /// so a compile-time loop with fixed arguments reuses one trampoline.
    static EXTERNAL_TRAMPOLINES: std::cell::RefCell<Vec<(String, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static EXTERNAL_ENGINES: std::cell::RefCell<
        Vec<inkwell::execution_engine::ExecutionEngine<'static>>,
    > = const { std::cell::RefCell::new(Vec::new()) };
}

/// Executes an external `linkable` function with constant arguments at compile
/// time by JIT-compiling a tiny host trampoline (§5.5: the compile-time library
/// is the host process, so host libc symbols resolve).
#[allow(unsafe_code)]
pub fn jit_call_external(
    symbol: &str,
    arguments: &[JitExternalArgument],
    return_type: Option<(u8, bool)>,
) -> Result<Option<i128>, String> {
    use inkwell::targets::{InitializationConfig, Target};
    if arguments.len() > 6 {
        return Err("too many external compile-time arguments".to_string());
    }
    let mut key = format!("{symbol}|{return_type:?}");
    for argument in arguments {
        match argument {
            JitExternalArgument::Integer {
                value,
                bytes,
                signed,
            } => key.push_str(&format!("|i{bytes}{signed}:{value}")),
            JitExternalArgument::Float { value, bytes } => {
                key.push_str(&format!("|f{bytes}:{:x}", value.to_bits()))
            }
            JitExternalArgument::Bytes(bytes) => {
                key.push_str("|b");
                for byte in bytes {
                    key.push_str(&format!("{byte:02x}"));
                }
            }
        }
    }
    let cached = EXTERNAL_TRAMPOLINES.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|(cached_key, _)| *cached_key == key)
            .map(|(_, address)| *address)
    });
    let address = if let Some(address) = cached {
        address
    } else {
        Target::initialize_native(&InitializationConfig::default())
            .map_err(|error| format!("cannot initialise the host JIT target: {error}"))?;
        let context: &'static Context = Box::leak(Box::new(Context::create()));
        let module = context.create_module("nsc.ct.external");
        let builder = context.create_builder();
        let return_type =
            return_type.map(|(bytes, signed)| (context_int_type(context, bytes), signed));
        let parameters: Vec<inkwell::types::BasicMetadataTypeEnum<'_>> = Vec::new();
        let callable_type = match return_type {
            None => context.void_type().fn_type(&parameters, true),
            Some((int_type, _)) => int_type.fn_type(&parameters, true),
        };
        let external = module.add_function(symbol, callable_type, None);
        let wrapper_type = context.i64_type().fn_type(&[], false);
        let wrapper = module.add_function("nsc_ct_external_call", wrapper_type, None);
        let entry = context.append_basic_block(wrapper, "entry");
        builder.position_at_end(entry);
        let mut call_arguments: Vec<inkwell::values::BasicMetadataValueEnum<'_>> = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            let value = match argument {
                JitExternalArgument::Integer {
                    value,
                    bytes,
                    signed,
                } => {
                    // C default argument promotions: integers narrower than
                    // `int` are passed as i32.
                    let width = if *bytes < 4 { 4 } else { u32::from(*bytes) };
                    let int_type = match width {
                        4 => context.i32_type(),
                        8 => context.i64_type(),
                        other => {
                            return Err(format!(
                                "unsupported compile-time external integer width {other}"
                            ))
                        }
                    };
                    int_type.const_int(*value as u64, *signed).into()
                }
                JitExternalArgument::Float { value, bytes } => {
                    if *bytes == 4 {
                        // Variadic floats are promoted to double.
                        context.f64_type().const_float(*value).into()
                    } else {
                        context.f64_type().const_float(*value).into()
                    }
                }
                JitExternalArgument::Bytes(bytes) => {
                    let array_type = context.i8_type().array_type(bytes.len() as u32);
                    let initializer = context.const_string(bytes, false);
                    let global = module.add_global(array_type, None, &format!("nsc_ct_arg{index}"));
                    global.set_initializer(&initializer);
                    global.as_pointer_value().into()
                }
            };
            call_arguments.push(value);
        }
        let call = builder
            .build_call(external, &call_arguments, "ct_call")
            .map_err(|error| format!("cannot build compile-time external call: {error}"))?;
        let zero = context.i64_type().const_zero();
        let result = match (return_type, call.try_as_basic_value()) {
            (Some((_, signed)), ValueKind::Basic(value)) => {
                let value = value.into_int_value();
                builder
                    .build_int_cast_sign_flag(value, context.i64_type(), signed, "ct_result")
                    .map_err(|error| format!("cannot convert compile-time result: {error}"))?
            }
            _ => zero,
        };
        builder
            .build_return(Some(&result))
            .map_err(|error| format!("cannot return compile-time result: {error}"))?;
        let engine = module
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .map_err(|error| format!("cannot create compile-time JIT: {error}"))?;
        let address = engine
            .get_function_address("nsc_ct_external_call")
            .map_err(|error| format!("cannot find compile-time trampoline: {error}"))?;
        EXTERNAL_ENGINES.with(|engines| engines.borrow_mut().push(engine));
        EXTERNAL_TRAMPOLINES.with(|cache| {
            cache.borrow_mut().push((key, address));
        });
        address
    };
    let wrapper: extern "C" fn() -> u64 =
        unsafe { std::mem::transmute::<usize, extern "C" fn() -> u64>(address) };
    let result = wrapper();
    match return_type {
        None => Ok(None),
        Some((bytes, signed)) => {
            let bits = u32::from(bytes) * 8;
            let mask = if bits >= 64 {
                u64::MAX
            } else {
                (1u64 << bits) - 1
            };
            let truncated = result & mask;
            if signed && bits < 64 && truncated & (1u64 << (bits - 1)) != 0 {
                Ok(Some((truncated | !mask) as i128))
            } else {
                Ok(Some(truncated as i128))
            }
        }
    }
}

fn context_int_type<'ctx>(context: &'ctx Context, bytes: u8) -> inkwell::types::IntType<'ctx> {
    match bytes {
        1 => context.i8_type(),
        2 => context.i16_type(),
        4 => context.i32_type(),
        _ => context.i64_type(),
    }
}

/// JIT-evaluates an integer-valued function at compile time (§11.4).
///
/// LLVM 18 no longer ships an IR interpreter, so compile-time execution uses the
/// host MCJIT backend. Only functions whose parameters and result are integers of
/// at most 64 bits are eligible; other cases return `Ok(None)` so callers can
/// fall back to the interpreter. The function's body must already be checked by
/// semantic analysis, and the program must not be cross-compiled.
#[allow(unsafe_code)]
pub fn jit_evaluate_integer_function(
    ast: &Ast,
    sema: &SemaResult,
    function: u32,
    arguments: &[i128],
) -> Result<Option<i128>, String> {
    use inkwell::targets::{InitializationConfig, Target};
    let info = &sema.functions[function as usize];
    let Some(return_type) = info.return_type else {
        return Ok(None);
    };
    let (result_bytes, result_signed) = match sema.types.get(return_type) {
        Type::Integer { bytes, signed } if *bytes <= 8 => (*bytes, *signed),
        _ => return Ok(None),
    };
    if info.body.is_none() || info.parameters.len() != arguments.len() {
        return Ok(None);
    }
    let mut parameter_widths = Vec::with_capacity(info.parameters.len());
    for parameter in &info.parameters {
        match sema.types.get(parameter.ty) {
            Type::Integer { bytes, signed } if *bytes <= 8 => {
                parameter_widths.push((*bytes, *signed));
            }
            _ => return Ok(None),
        }
    }
    Target::initialize_native(&InitializationConfig::default())
        .map_err(|error| format!("cannot initialise the host JIT target: {error}"))?;
    let context = Context::create();
    let options = CodegenOptions {
        optimization_level: 0,
        target: None,
        emit_launcher: false,
    };
    let module = generate_module(&context, ast, sema, &options)?;
    let engine = module
        .create_jit_execution_engine(inkwell::OptimizationLevel::None)
        .map_err(|error| format!("cannot create the JIT execution engine: {error}"))?;
    if arguments.len() > 6 {
        return Ok(None);
    }
    let address = engine
        .get_function_address(&info.mangled)
        .map_err(|error| format!("cannot find the JIT function '{}': {error}", info.name))?;
    // MCJIT's run_function does not support all argument lists, so call the
    // generated code through its address. Integer arguments of at most 64 bits
    // are passed as u64 (the low bits are what the callee reads); the result is
    // truncated to the declared width below.
    let arguments: Vec<u64> = arguments.iter().map(|argument| *argument as u64).collect();
    let result = unsafe {
        match arguments.len() {
            0 => std::mem::transmute::<usize, extern "C" fn() -> u64>(address)(),
            1 => std::mem::transmute::<usize, extern "C" fn(u64) -> u64>(address)(arguments[0]),
            2 => std::mem::transmute::<usize, extern "C" fn(u64, u64) -> u64>(address)(
                arguments[0],
                arguments[1],
            ),
            3 => std::mem::transmute::<usize, extern "C" fn(u64, u64, u64) -> u64>(address)(
                arguments[0],
                arguments[1],
                arguments[2],
            ),
            4 => std::mem::transmute::<usize, extern "C" fn(u64, u64, u64, u64) -> u64>(address)(
                arguments[0],
                arguments[1],
                arguments[2],
                arguments[3],
            ),
            5 => {
                std::mem::transmute::<usize, extern "C" fn(u64, u64, u64, u64, u64) -> u64>(address)(
                    arguments[0],
                    arguments[1],
                    arguments[2],
                    arguments[3],
                    arguments[4],
                )
            }
            _ => std::mem::transmute::<usize, extern "C" fn(u64, u64, u64, u64, u64, u64) -> u64>(
                address,
            )(
                arguments[0],
                arguments[1],
                arguments[2],
                arguments[3],
                arguments[4],
                arguments[5],
            ),
        }
    };
    let mask = if result_bytes >= 8 {
        u128::MAX
    } else {
        (1u128 << (u32::from(result_bytes) * 8)) - 1
    };
    let truncated = u128::from(result) & mask;
    Ok(Some(if result_signed {
        let sign_bit = 1u128 << (u32::from(result_bytes) * 8 - 1);
        if truncated & sign_bit != 0 {
            (truncated | !mask) as i128
        } else {
            truncated as i128
        }
    } else {
        truncated as i128
    }))
}

struct StructTypeInfo<'ctx> {
    llvm_type: StructType<'ctx>,
    semantic_to_llvm: Vec<u32>,
}

struct LoopInfo<'ctx> {
    label: Option<String>,
    break_block: BasicBlock<'ctx>,
    continue_block: BasicBlock<'ctx>,
}

/// One active lexical trap frame while lowering statements (§5.10.4).
struct TrapFrame<'ctx> {
    /// Storage of the thrown value: `{ typeinfo, payload }`.
    exception_slot: PointerValue<'ctx>,
    /// Block that matches catch clauses.
    dispatch: inkwell::basic_block::BasicBlock<'ctx>,
    /// Whether this frame is a `catch` handler (throws skip it).
    is_handler: bool,
    /// For a catch handler: its trap's finally-propagate block, if any.
    finally_propagate: Option<inkwell::basic_block::BasicBlock<'ctx>>,
}

struct Generator<'ctx, 'a> {
    context: &'ctx Context,
    module: Module<'ctx>,
    builder: Builder<'ctx>,
    ast: &'a Ast,
    sema: &'a SemaResult,
    options: &'a CodegenOptions,
    functions: HashMap<u32, FunctionValue<'ctx>>,
    globals: HashMap<u32, GlobalValue<'ctx>>,
    local_slots: HashMap<u32, PointerValue<'ctx>>,
    struct_types: HashMap<u32, StructTypeInfo<'ctx>>,
    loops: Vec<LoopInfo<'ctx>>,
    current_function: u32,
    current_return: Option<TypeId>,
    current_this_slot: Option<PointerValue<'ctx>>,
    launcher_initializers: Vec<u32>,
    malloc_fn: Option<FunctionValue<'ctx>>,
    free_fn: Option<FunctionValue<'ctx>>,
    exit_fn: Option<FunctionValue<'ctx>>,
    typeinfo_globals: HashMap<u32, GlobalValue<'ctx>>,
    vtable_globals: HashMap<u32, GlobalValue<'ctx>>,
    interface_tables: HashMap<u32, GlobalValue<'ctx>>,
    trap_stack: Vec<TrapFrame<'ctx>>,
    type_key_globals: HashMap<TypeId, GlobalValue<'ctx>>,
    /// Static closure objects created for function values (§2.7.9).
    closure_globals: HashMap<u32, GlobalValue<'ctx>>,
    /// Static instance backing the platform `DefaultAllocator` (§15.2).
    default_allocator_instance: Option<GlobalValue<'ctx>>,
    /// Class index of the platform `DefaultAllocator`.
    default_allocator_class: Option<u32>,
    /// Whether the function being generated contains a `verbatim` block (§9.8).
    current_function_verbatim: bool,
    /// Nesting depth of `@( ... )` no-optimize expressions being generated
    /// (§14.3.1).
    verbatim_expression_depth: u32,
    /// Slot holding the current literal's closure environment pointer.
    current_env_slot: Option<PointerValue<'ctx>>,
    builtin_exceptions: HashMap<u32, GlobalValue<'ctx>>,
    literal_globals: HashMap<NodeId, GlobalValue<'ctx>>,
}

impl<'ctx, 'a> Generator<'ctx, 'a> {
    fn run(&mut self) -> Result<(), String> {
        self.ensure_libc()?;
        self.prepare_struct_types()?;
        self.declare_functions()?;
        self.declare_globals()?;
        self.build_class_metadata()?;
        self.generate_functions()?;
        if self.options.emit_launcher {
            self.generate_launcher()?;
        }
        let _ = self.options;
        Ok(())
    }

    /// Declares the small libc surface used by `heap` and `dispose` (§12.1).
    fn ensure_libc(&mut self) -> Result<(), String> {
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let malloc_type = pointer_type.fn_type(&[self.context.i64_type().into()], false);
        let malloc = self
            .module
            .get_function("malloc")
            .unwrap_or_else(|| self.module.add_function("malloc", malloc_type, None));
        let free_type = self
            .context
            .void_type()
            .fn_type(&[pointer_type.into()], false);
        let free = self
            .module
            .get_function("free")
            .unwrap_or_else(|| self.module.add_function("free", free_type, None));
        let exit_type = self
            .context
            .void_type()
            .fn_type(&[self.context.i32_type().into()], false);
        let exit = self
            .module
            .get_function("_exit")
            .unwrap_or_else(|| self.module.add_function("_exit", exit_type, None));
        self.malloc_fn = Some(malloc);
        self.free_fn = Some(free);
        self.exit_fn = Some(exit);
        Ok(())
    }

    // -- types -------------------------------------------------------------

    fn type_of(&self, node: NodeId) -> TypeId {
        self.sema.node_types[node as usize].unwrap_or(TypeId::ERROR)
    }

    fn llvm_type(&mut self, ty: TypeId) -> Result<BasicTypeEnum<'ctx>, String> {
        let ty_kind = self.sema.types.get(ty).clone();
        Ok(match ty_kind {
            Type::Error | Type::Void | Type::Boolean => self.context.i8_type().into(),
            Type::Integer { bytes, .. } => self.int_type(bytes).into(),
            Type::Float { bytes } => {
                if bytes == 4 {
                    self.context.f32_type().into()
                } else {
                    self.context.f64_type().into()
                }
            }
            Type::Decimal { bytes } => self.int_type(bytes).into(),
            Type::Array {
                dimensions,
                element,
            } => {
                let mut current = self.llvm_type(element)?;
                for dimension in dimensions.iter().rev() {
                    let size = u32::try_from(*dimension)
                        .map_err(|_| "array dimension is too large".to_string())?;
                    current = current.array_type(size).into();
                }
                current
            }
            Type::Vla { element, length } => {
                let pointer = self.context.ptr_type(AddressSpace::default());
                let length_type = self.llvm_type(length)?;
                let _ = element;
                self.context
                    .struct_type(&[pointer.into(), length_type], false)
                    .into()
            }
            Type::Pointer { .. } | Type::Function { .. } => {
                self.context.ptr_type(AddressSpace::default()).into()
            }
            Type::Named(index) => match self.sema.type_defs[index as usize].kind {
                TypeDefKind::Enumeration => {
                    let underlying = self.sema.type_defs[index as usize]
                        .underlying
                        .ok_or_else(|| "enumeration without underlying type".to_string())?;
                    self.llvm_type(underlying)?
                }
                TypeDefKind::Structure => self.struct_type(index)?.into(),
                TypeDefKind::Class | TypeDefKind::Interface => {
                    self.context.ptr_type(AddressSpace::default()).into()
                }
                TypeDefKind::Variant | TypeDefKind::Union => self.instance_llvm_type(ty)?,
            },
        })
    }

    fn int_type(&self, bytes: u8) -> IntType<'ctx> {
        match bytes {
            1 => self.context.i8_type(),
            2 => self.context.i16_type(),
            4 => self.context.i32_type(),
            16 => self.context.i128_type(),
            _ => self.context.i64_type(),
        }
    }

    fn zero_value(&mut self, ty: TypeId) -> Result<BasicValueEnum<'ctx>, String> {
        let llvm_type = self.llvm_type(ty)?;
        Ok(match llvm_type {
            BasicTypeEnum::IntType(int_type) => int_type.const_zero().into(),
            BasicTypeEnum::FloatType(float_type) => float_type.const_zero().into(),
            BasicTypeEnum::PointerType(pointer_type) => pointer_type.const_zero().into(),
            BasicTypeEnum::ArrayType(array_type) => array_type.const_zero().into(),
            BasicTypeEnum::StructType(struct_type) => struct_type.const_zero().into(),
            _ => return Err("cannot build a zero value of this type".to_string()),
        })
    }

    fn prepare_struct_types(&mut self) -> Result<(), String> {
        let structures: Vec<u32> = self
            .sema
            .type_defs
            .iter()
            .enumerate()
            .filter(|(_, definition)| {
                definition.generic_parameters.is_empty()
                    && matches!(definition.kind, TypeDefKind::Structure | TypeDefKind::Class)
            })
            .map(|(index, _)| index as u32)
            .collect();
        for index in structures {
            self.struct_type(index)?;
        }
        Ok(())
    }

    fn struct_type(&mut self, index: u32) -> Result<StructType<'ctx>, String> {
        if let Some(info) = self.struct_types.get(&index) {
            return Ok(info.llvm_type);
        }
        let definition = &self.sema.type_defs[index as usize];
        if !matches!(definition.kind, TypeDefKind::Structure | TypeDefKind::Class) {
            return Err("this type has no instance layout".to_string());
        }
        let fields = definition.fields.clone();
        let size = definition.instance_size;
        let is_class = definition.kind == TypeDefKind::Class;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let mut llvm_fields: Vec<BasicTypeEnum<'ctx>> = Vec::new();
        let mut semantic_to_llvm = Vec::with_capacity(fields.len());
        let mut offset: u64 = 0;
        if is_class {
            // Class header: vtable pointer, type information pointer, then the
            // allocator used by explicit-allocator heap units (null otherwise).
            llvm_fields.push(pointer_type.into());
            llvm_fields.push(pointer_type.into());
            llvm_fields.push(pointer_type.into());
            offset = 3 * u64::from(self.sema.types.pointer_size());
        }
        for field in &fields {
            if field.offset > offset {
                let padding = u32::try_from(field.offset - offset)
                    .map_err(|_| "padding too large".to_string())?;
                llvm_fields.push(self.context.i8_type().array_type(padding).into());
            }
            let field_type = self.llvm_type(field.ty)?;
            semantic_to_llvm.push(u32::try_from(llvm_fields.len()).unwrap_or(0));
            llvm_fields.push(field_type);
            let (field_size, _) = self.sema.size_align(field.ty);
            offset = field.offset + field_size;
        }
        if size > offset {
            let padding =
                u32::try_from(size - offset).map_err(|_| "padding too large".to_string())?;
            llvm_fields.push(self.context.i8_type().array_type(padding).into());
        }
        let llvm_type = self.context.struct_type(&llvm_fields, true);
        self.struct_types.insert(
            index,
            StructTypeInfo {
                llvm_type,
                semantic_to_llvm,
            },
        );
        Ok(llvm_type)
    }

    fn function_type(&mut self, function_index: u32) -> Result<FunctionType<'ctx>, String> {
        let environment = self.sema.functions[function_index as usize].environment;
        let info = &self.sema.functions[function_index as usize];
        let parameter_types = info.parameters.clone();
        let return_type = info.return_type;
        let mut parameter_metadata = Vec::with_capacity(parameter_types.len() + 1);
        if environment {
            parameter_metadata.push(self.context.ptr_type(AddressSpace::default()).into());
        }
        for parameter in &parameter_types {
            parameter_metadata.push(self.llvm_parameter_type(parameter)?.into());
        }
        let wildcard = self.sema.functions[function_index as usize].wildcard;
        Ok(match return_type {
            Some(ty) => {
                let llvm_return = self.llvm_type(ty)?;
                llvm_return.fn_type(&parameter_metadata, wildcard)
            }
            None => self
                .context
                .void_type()
                .fn_type(&parameter_metadata, wildcard),
        })
    }

    fn llvm_parameter_type(
        &mut self,
        parameter: &ParameterInfo,
    ) -> Result<BasicTypeEnum<'ctx>, String> {
        if parameter.by_ref {
            Ok(self.context.ptr_type(AddressSpace::default()).into())
        } else {
            self.llvm_type(parameter.ty)
        }
    }

    // -- declarations ------------------------------------------------------

    fn declare_functions(&mut self) -> Result<(), String> {
        for index in 0..self.sema.functions.len() as u32 {
            // Generic function templates are only lowered through their
            // instantiations (§10.1).
            if !self.sema.functions[index as usize]
                .generic_parameters
                .is_empty()
            {
                continue;
            }
            let signature = self.function_type(index)?;
            let mangled = self.sema.functions[index as usize].mangled.clone();
            let function = self.module.add_function(&mangled, signature, None);
            if let Some(convention) = self.sema.functions[index as usize].calling_convention {
                if let Some(cc) = llvm_calling_convention(convention) {
                    function.set_call_conventions(cc);
                }
            }
            self.functions.insert(index, function);
        }
        Ok(())
    }

    /// Creates the per-class type information and virtual dispatch tables
    /// (§13.1): typeinfo = `{ name, base }`, vtable = array of method pointers.
    fn build_class_metadata(&mut self) -> Result<(), String> {
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let classes: Vec<u32> = self
            .sema
            .type_defs
            .iter()
            .enumerate()
            .filter(|(_, definition)| {
                // Generic declarations are templates and get no metadata of
                // their own; their instances do (§10.1).
                definition.generic_parameters.is_empty()
                    && matches!(definition.kind, TypeDefKind::Class | TypeDefKind::Interface)
            })
            .map(|(index, _)| index as u32)
            .collect();

        // Type information: [name, base typeinfo, interface table, null].
        let typeinfo_type = pointer_type.array_type(4);
        for &index in &classes {
            let name = self.sema.type_defs[index as usize].qualified_name.clone();
            let string_value = self.context.const_string(name.as_bytes(), false);
            let name_global = self.module.add_global(
                string_value.get_type(),
                None,
                &format!("nsc.class_name.{index}"),
            );
            name_global.set_initializer(&string_value);
            name_global.set_constant(true);
            let typeinfo_global =
                self.module
                    .add_global(typeinfo_type, None, &format!("nsc.typeinfo.{index}"));
            let initializer = pointer_type.const_array(&[
                name_global.as_pointer_value(),
                pointer_type.const_zero(),
                pointer_type.const_zero(),
                pointer_type.const_zero(),
            ]);
            typeinfo_global.set_initializer(&initializer);
            typeinfo_global.set_constant(true);
            self.typeinfo_globals.insert(index, typeinfo_global);
        }
        // Interface dispatch tables (§3.7.3): each class gets a terminated array
        // of { interface typeinfo, interface vtable } pairs.
        for &index in &classes {
            let mut entries: Vec<(TypeId, Vec<u32>)> = Vec::new();
            let mut chain = Vec::new();
            let mut current = self.sema.type_defs[index as usize].base;
            while let Some(base) = current {
                chain.push(base);
                current = match self.sema.types.get(base) {
                    Type::Named(base_index) => self.sema.type_defs[*base_index as usize].base,
                    _ => None,
                };
            }
            chain.reverse();
            for base in chain {
                if let Type::Named(base_index) = self.sema.types.get(base) {
                    for entry in self.sema.type_defs[*base_index as usize]
                        .interface_dispatch
                        .clone()
                    {
                        if let Some(existing) =
                            entries.iter_mut().find(|(iface, _)| *iface == entry.0)
                        {
                            *existing = entry;
                        } else {
                            entries.push(entry);
                        }
                    }
                }
            }
            for entry in self.sema.type_defs[index as usize]
                .interface_dispatch
                .clone()
            {
                if let Some(existing) = entries.iter_mut().find(|(iface, _)| *iface == entry.0) {
                    *existing = entry;
                } else {
                    entries.push(entry);
                }
            }
            if entries.is_empty() {
                continue;
            }
            let mut table_values: Vec<PointerValue<'ctx>> = Vec::new();
            let class_constants = self.sema.type_defs[index as usize]
                .interface_dispatch_constants
                .clone();
            for (iface_type, impl_methods) in entries {
                let Type::Named(iface_index) = self.sema.types.get(iface_type) else {
                    continue;
                };
                let Some(iface_typeinfo) = self.typeinfo_globals.get(iface_index).copied() else {
                    continue;
                };
                let impl_constants: Vec<u32> = class_constants
                    .iter()
                    .find(|(interface, _)| *interface == iface_type)
                    .map(|(_, constants)| constants.clone())
                    .unwrap_or_default();
                let vtable_type = pointer_type
                    .array_type(impl_methods.len() as u32 + impl_constants.len() as u32);
                let vtable_global = self.module.add_global(
                    vtable_type,
                    None,
                    &format!("nsc.iface_vtable.{index}.{iface_index}"),
                );
                let implementations: Vec<FunctionValue<'ctx>> = impl_methods
                    .iter()
                    .filter_map(|method| self.functions.get(method).copied())
                    .collect();
                let mut values: Vec<PointerValue<'ctx>> = implementations
                    .iter()
                    .map(|function| function.as_global_value().as_pointer_value())
                    .collect();
                for constant in impl_constants {
                    values.push(
                        self.globals
                            .get(&constant)
                            .map_or(pointer_type.const_zero(), |global| {
                                global.as_pointer_value()
                            }),
                    );
                }
                vtable_global.set_initializer(&pointer_type.const_array(&values));
                vtable_global.set_constant(true);
                table_values.push(iface_typeinfo.as_pointer_value());
                table_values.push(vtable_global.as_pointer_value());
            }
            table_values.push(pointer_type.const_zero());
            table_values.push(pointer_type.const_zero());
            let table_type = pointer_type.array_type(table_values.len() as u32);
            let table_global =
                self.module
                    .add_global(table_type, None, &format!("nsc.iface_table.{index}"));
            table_global.set_initializer(&pointer_type.const_array(&table_values));
            table_global.set_constant(true);
            self.interface_tables.insert(index, table_global);
        }

        // Static instances for the Built-In Library exception classes so that
        // runtime exception sources can throw them (§15.2).
        const BUILTIN_EXCEPTIONS: [&str; 6] = [
            "Error",
            "NotImplementedError",
            "DivideByZeroError",
            "OutOfRangeError",
            "AllocateFailedError",
            "DeallocateFailedError",
        ];
        for (index, definition) in self.sema.type_defs.iter().enumerate() {
            if !BUILTIN_EXCEPTIONS.contains(&definition.qualified_name.as_str()) {
                continue;
            }
            let instance_type = self.struct_type(index as u32)?;
            let global =
                self.module
                    .add_global(instance_type, None, &format!("nsc.exception.{index}"));
            // InnerError defaults to Optional.Null (tag 1) rather than the
            // zero-initialized Optional.Value(null) (§15.2).
            let pointer_type = self.context.ptr_type(AddressSpace::default());
            let initializer = match definition.fields.first() {
                Some(field) => {
                    let field_type = self.llvm_type(field.ty)?;
                    let BasicTypeEnum::ArrayType(array_type) = field_type else {
                        return Err("exception field must be a variant".to_string());
                    };
                    let mut bytes: Vec<inkwell::values::IntValue<'ctx>> =
                        Vec::with_capacity(array_type.len() as usize);
                    for position in 0..array_type.len() {
                        let value = if position == 0 {
                            self.context.i8_type().const_int(1, false)
                        } else {
                            self.context.i8_type().const_zero()
                        };
                        bytes.push(value);
                    }
                    let field_value = self.context.i8_type().const_array(&bytes);
                    instance_type.const_named_struct(&[
                        pointer_type.const_null().into(),
                        pointer_type.const_null().into(),
                        pointer_type.const_null().into(),
                        field_value.into(),
                    ])
                }
                None => instance_type.const_zero(),
            };
            global.set_initializer(&initializer);
            self.builtin_exceptions.insert(index as u32, global);
        }

        for &index in &classes {
            let base_global = match self.sema.type_defs[index as usize].base {
                Some(base_type) => match self.sema.types.get(base_type) {
                    Type::Named(base_index) => self.typeinfo_globals.get(base_index).copied(),
                    _ => None,
                },
                None => None,
            };
            let name_pointer = {
                let name = self.sema.type_defs[index as usize].qualified_name.clone();
                let string_value = self.context.const_string(name.as_bytes(), false);
                // Reuse the existing name global by name lookup.
                self.module
                    .get_global(&format!("nsc.class_name.{index}"))
                    .unwrap_or_else(|| {
                        let global = self.module.add_global(
                            string_value.get_type(),
                            None,
                            &format!("nsc.class_name.{index}"),
                        );
                        global.set_initializer(&string_value);
                        global.set_constant(true);
                        global
                    })
            };
            let base_pointer = base_global.map_or_else(
                || pointer_type.const_zero(),
                |global| global.as_pointer_value(),
            );
            let interface_table = self.interface_tables.get(&index).map_or_else(
                || pointer_type.const_zero(),
                |global| global.as_pointer_value(),
            );
            let initializer = pointer_type.const_array(&[
                name_pointer.as_pointer_value(),
                base_pointer,
                interface_table,
                pointer_type.const_zero(),
            ]);
            if let Some(typeinfo_global) = self.typeinfo_globals.get(&index) {
                typeinfo_global.set_initializer(&initializer);
            }
        }

        // Virtual dispatch tables reference the declared functions.
        for &index in &classes {
            let slots = self.sema.type_defs[index as usize].vtable.clone();
            let vtable_type = pointer_type.array_type(slots.len() as u32);
            let vtable_global =
                self.module
                    .add_global(vtable_type, None, &format!("nsc.vtable.{index}"));
            let values: Vec<PointerValue<'ctx>> = slots
                .iter()
                .filter_map(|method| {
                    self.functions
                        .get(method)
                        .map(|function| function.as_global_value().as_pointer_value())
                })
                .collect();
            let initializer = pointer_type.const_array(&values);
            vtable_global.set_initializer(&initializer);
            vtable_global.set_constant(true);
            self.vtable_globals.insert(index, vtable_global);
        }
        Ok(())
    }

    fn declare_globals(&mut self) -> Result<(), String> {
        // The platform-provided DefaultAllocator points at a static instance of
        // its class (§5.4, §15.2).
        let default_allocator_global = self.sema.default_allocator_global;
        if let Some(global_index) = default_allocator_global {
            let class_index = self
                .sema
                .type_defs
                .iter()
                .position(|definition| definition.name == "DefaultAllocatorImpl")
                .map(|index| index as u32);
            if let Some(class_index) = class_index {
                let instance_type = self.struct_type(class_index)?;
                let instance = self
                    .module
                    .add_global(instance_type, None, "nsc.default_allocator");
                instance.set_initializer(&instance_type.const_zero());
                self.default_allocator_instance = Some(instance);
                self.default_allocator_class = Some(class_index);
                let _ = global_index;
            }
        }
        for index in 0..self.sema.globals.len() as u32 {
            let (mangled, ty, fixed, init, linkable) = {
                let info = &self.sema.globals[index as usize];
                (
                    info.mangled.clone(),
                    info.ty,
                    info.fixed,
                    info.init,
                    info.linkable,
                )
            };
            let llvm_type = self.llvm_type(ty)?;
            let global = self.module.add_global(llvm_type, None, &mangled);
            if default_allocator_global == Some(index) {
                let instance = self
                    .default_allocator_instance
                    .ok_or_else(|| "missing DefaultAllocator instance".to_string())?;
                global.set_initializer(&instance.as_pointer_value());
                global.set_constant(true);
                self.globals.insert(index, global);
                continue;
            }
            if linkable {
                // A linkable global keeps its external symbol. With no
                // initializer it is an external declaration provided at link time.
                if let Some(initializer) = init {
                    if let Some(value) = self.const_scalar(initializer) {
                        global.set_initializer(&value);
                    } else {
                        self.launcher_initializers.push(index);
                    }
                }
                self.globals.insert(index, global);
                continue;
            }
            // Verbatim initializers must not be compile-time evaluated (§9.8).
            let verbatim = self.sema.globals[index as usize].verbatim;
            let scalar = if verbatim {
                None
            } else {
                init.and_then(|node| self.const_scalar(node))
            };
            match scalar {
                Some(value) => {
                    global.set_initializer(&value);
                    global.set_constant(fixed);
                }
                None => {
                    // Runtime initializers are written by the launcher, so the
                    // storage must be writable even for constants (§14.2).
                    let zero = self.zero_value(ty)?;
                    global.set_initializer(&zero);
                    if init.is_some() {
                        self.launcher_initializers.push(index);
                    }
                }
            }
            self.globals.insert(index, global);
        }
        Ok(())
    }

    fn const_scalar(&mut self, node: NodeId) -> Option<BasicValueEnum<'ctx>> {
        let ty = self.type_of(node);
        match self.ast.node(node).kind.clone() {
            NodeKind::IntegerLiteral(literal_value) => {
                let value = literal::decode_integer(&literal_value.raw).ok()?;
                let llvm_type = self.llvm_type(ty).ok()?;
                let int_type = llvm_type.into_int_type();
                Some(int_type.const_int(value as u64, false).into())
            }
            NodeKind::FloatLiteral(literal_value) => {
                let value = literal::decode_float(&literal_value.raw).ok()?;
                let llvm_type = self.llvm_type(ty).ok()?;
                Some(llvm_type.into_float_type().const_float(value).into())
            }
            NodeKind::BooleanLiteral(value) => Some(
                self.context
                    .i8_type()
                    .const_int(u64::from(value), false)
                    .into(),
            ),
            NodeKind::CharacterLiteral(literal_value) => {
                let decoded = literal::decode_character(&literal_value.raw).ok()?;
                let llvm_type = self.llvm_type(ty).ok()?;
                Some(
                    llvm_type
                        .into_int_type()
                        .const_int(u64::from(u32::from(decoded.character)), false)
                        .into(),
                )
            }
            _ => None,
        }
    }

    // -- functions ---------------------------------------------------------

    fn generate_functions(&mut self) -> Result<(), String> {
        for index in 0..self.sema.functions.len() as u32 {
            if !self.sema.functions[index as usize]
                .generic_parameters
                .is_empty()
            {
                continue;
            }
            let function = *self
                .functions
                .get(&index)
                .ok_or_else(|| "missing function declaration".to_string())?;
            let (body, locals, return_type, method_of) = {
                let info = &self.sema.functions[index as usize];
                (
                    info.body,
                    info.locals.clone(),
                    info.return_type,
                    info.method_of,
                )
            };
            let Some(body) = body else {
                continue;
            };
            if self
                .sema
                .compile_time_side_effect_functions
                .contains(&index)
            {
                // A method that writes outer compile-time variables has no
                // runtime storage for that side effect; runtime construction and
                // disposal of its owner are rejected below (§11.4/§11.8).
                let entry = self.context.append_basic_block(function, "entry");
                self.builder.position_at_end(entry);
                if let Some(ty) = return_type {
                    let value = self.zero_value(ty)?;
                    self.builder
                        .build_return(Some(&value))
                        .map_err(|error| format!("cannot emit return: {error}"))?;
                } else {
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot emit return: {error}"))?;
                }
                continue;
            }
            let _ = body;
            self.current_function = index;
            self.current_return = return_type;
            self.current_function_verbatim = false;
            self.local_slots.clear();
            self.current_this_slot = None;
            self.current_env_slot = None;
            self.loops.clear();

            let entry = self.context.append_basic_block(function, "entry");
            self.builder.position_at_end(entry);
            if self.sema.functions[index as usize].environment {
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let env_slot = self
                    .builder
                    .build_alloca(pointer_type, "environment")
                    .map_err(|error| format!("cannot allocate environment: {error}"))?;
                let env_value = function
                    .get_nth_param(0)
                    .ok_or_else(|| "literal has no environment parameter".to_string())?;
                self.builder
                    .build_store(env_slot, env_value)
                    .map_err(|error| format!("cannot store environment: {error}"))?;
                self.current_env_slot = Some(env_slot);
            }
            if method_of.is_some() {
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let this_slot = self
                    .builder
                    .build_alloca(pointer_type, "this")
                    .map_err(|error| format!("cannot allocate this: {error}"))?;
                let this_value = function
                    .get_nth_param(0)
                    .ok_or_else(|| "method has no this parameter".to_string())?;
                self.builder
                    .build_store(this_slot, this_value)
                    .map_err(|error| format!("cannot store this: {error}"))?;
                self.current_this_slot = Some(this_slot);
            }
            for (local_index, local) in locals.iter().enumerate() {
                if matches!(local.storage, Storage::Capture(_)) {
                    continue;
                }
                // Locals of dropped compile-time-only blocks need no storage
                // (§11.4).
                if self
                    .sema
                    .dead_locals
                    .contains(&(self.current_function, local_index as u32))
                {
                    continue;
                }
                let llvm_type = if matches!(local.storage, Storage::Heap | Storage::Reference) {
                    self.context.ptr_type(AddressSpace::default()).into()
                } else {
                    self.llvm_type(local.ty)?
                };
                let slot = self
                    .builder
                    .build_alloca(llvm_type, &format!("local{local_index}"))
                    .map_err(|error| format!("cannot allocate local: {error}"))?;
                self.local_slots.insert(local_index as u32, slot);
            }
            for (local_index, local) in locals.iter().enumerate() {
                if let Some(parameter_index) = local.parameter {
                    let value = function
                        .get_nth_param(parameter_index)
                        .ok_or_else(|| "missing function parameter".to_string())?;
                    let slot = *self
                        .local_slots
                        .get(&(local_index as u32))
                        .ok_or_else(|| "missing parameter slot".to_string())?;
                    self.builder
                        .build_store(slot, value)
                        .map_err(|error| format!("cannot store parameter: {error}"))?;
                }
            }
            match body {
                crate::sema::FunctionBody::Block(block) => self.gen_block_contents(block)?,
                crate::sema::FunctionBody::Expression(expression) => {
                    let value = self.gen_expr(expression)?;
                    match return_type {
                        Some(_) => {
                            self.builder
                                .build_return(Some(&value))
                                .map_err(|error| format!("cannot return: {error}"))?;
                        }
                        None => {
                            self.builder
                                .build_return(None)
                                .map_err(|error| format!("cannot return: {error}"))?;
                        }
                    }
                }
                crate::sema::FunctionBody::BuiltinTerminate => {
                    let code = match function.get_nth_param(0) {
                        Some(value) => {
                            let value = value.into_int_value();
                            if value.get_type().get_bit_width() < 32 {
                                self.builder
                                    .build_int_z_extend(
                                        value,
                                        self.context.i32_type(),
                                        "terminate_code",
                                    )
                                    .map_err(|error| format!("cannot widen exit code: {error}"))?
                            } else if value.get_type().get_bit_width() > 32 {
                                self.builder
                                    .build_int_truncate(
                                        value,
                                        self.context.i32_type(),
                                        "terminate_code",
                                    )
                                    .map_err(|error| format!("cannot narrow exit code: {error}"))?
                            } else {
                                value
                            }
                        }
                        None => self.context.i32_type().const_zero(),
                    };
                    let exit = self
                        .exit_fn
                        .ok_or_else(|| "_exit is not declared".to_string())?;
                    self.builder
                        .build_call(exit, &[code.into()], "terminate")
                        .map_err(|error| format!("cannot emit Terminate: {error}"))?;
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::BuiltinAllocate => {
                    let size = function
                        .get_nth_param(1)
                        .ok_or_else(|| "Allocate has no size parameter".to_string())?
                        .into_int_value();
                    let malloc = self
                        .malloc_fn
                        .ok_or_else(|| "malloc is not declared".to_string())?;
                    let call = self
                        .builder
                        .build_call(malloc, &[size.into()], "allocate")
                        .map_err(|error| format!("cannot allocate: {error}"))?;
                    let pointer = match call.try_as_basic_value() {
                        ValueKind::Basic(value) => value.into_pointer_value(),
                        ValueKind::Instruction(_) => {
                            return Err("allocation produced no pointer".to_string())
                        }
                    };
                    let failed = self
                        .builder
                        .build_is_null(pointer, "allocation_failed")
                        .map_err(|error| format!("cannot check allocation: {error}"))?;
                    let fail_block = self.context.append_basic_block(function, "allocate_fail");
                    let ok_block = self.context.append_basic_block(function, "allocate_ok");
                    self.builder
                        .build_conditional_branch(failed, fail_block, ok_block)
                        .map_err(|error| format!("cannot branch: {error}"))?;
                    self.builder.position_at_end(ok_block);
                    self.builder
                        .build_return(Some(&pointer))
                        .map_err(|error| format!("cannot return: {error}"))?;
                    self.builder.position_at_end(fail_block);
                    let exit = self
                        .exit_fn
                        .ok_or_else(|| "_exit is not declared".to_string())?;
                    self.builder
                        .build_call(
                            exit,
                            &[self.context.i32_type().const_int(1, false).into()],
                            "terminate",
                        )
                        .map_err(|error| format!("cannot emit Terminate: {error}"))?;
                    self.builder
                        .build_unreachable()
                        .map_err(|error| format!("cannot emit unreachable: {error}"))?;
                }
                crate::sema::FunctionBody::BuiltinDeallocate => {
                    let block = function
                        .get_nth_param(1)
                        .ok_or_else(|| "Deallocate has no block parameter".to_string())?;
                    let free = self
                        .free_fn
                        .ok_or_else(|| "free is not declared".to_string())?;
                    self.builder
                        .build_call(free, &[block.into()], "deallocate")
                        .map_err(|error| format!("cannot deallocate: {error}"))?;
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::LocalBackingGet { parameter } => {
                    let pointer = function
                        .get_nth_param(parameter)
                        .ok_or_else(|| "missing backing parameter".to_string())?;
                    let pointer = pointer.into_pointer_value();
                    let value_type = return_type.ok_or_else(|| {
                        "local accessor getter requires a return type".to_string()
                    })?;
                    let llvm_type = self.llvm_type(value_type)?;
                    let value = self
                        .builder
                        .build_load(llvm_type, pointer, "accessor_load")
                        .map_err(|error| format!("cannot load accessor backing: {error}"))?;
                    self.builder
                        .build_return(Some(&value))
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::LocalBackingSet { parameter } => {
                    let pointer = function
                        .get_nth_param(parameter)
                        .ok_or_else(|| "missing backing parameter".to_string())?;
                    let pointer = pointer.into_pointer_value();
                    let value_index = if self.sema.functions[index as usize].parameters[0].by_ref {
                        1
                    } else {
                        0
                    };
                    let _ = value_index;
                    let value = function
                        .get_nth_param(1)
                        .ok_or_else(|| "accessor setter has no value parameter".to_string())?;
                    self.builder
                        .build_store(pointer, value)
                        .map_err(|error| format!("cannot store accessor backing: {error}"))?;
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::FreeBackingGet(global) => {
                    let global = *self
                        .globals
                        .get(&global)
                        .ok_or_else(|| "missing accessor backing global".to_string())?;
                    let value_type = return_type
                        .ok_or_else(|| "free accessor getter requires a return type".to_string())?;
                    let llvm_type = self.llvm_type(value_type)?;
                    let value = self
                        .builder
                        .build_load(llvm_type, global.as_pointer_value(), "accessor_load")
                        .map_err(|error| format!("cannot load accessor backing: {error}"))?;
                    self.builder
                        .build_return(Some(&value))
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::FreeBackingSet(global) => {
                    let global = *self
                        .globals
                        .get(&global)
                        .ok_or_else(|| "missing accessor backing global".to_string())?;
                    let value = function
                        .get_nth_param(0)
                        .ok_or_else(|| "accessor setter has no value parameter".to_string())?;
                    self.builder
                        .build_store(global.as_pointer_value(), value)
                        .map_err(|error| format!("cannot store accessor backing: {error}"))?;
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::BackingGet { owner, field_index } => {
                    let this_pointer = self
                        .current_this_slot
                        .ok_or_else(|| "accessor without this".to_string())?;
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let this = self
                        .builder
                        .build_load(pointer_type, this_pointer, "this")
                        .map_err(|error| format!("cannot load this: {error}"))?
                        .into_pointer_value();
                    let field_pointer = self
                        .struct_field_pointer(this, owner, field_index)?
                        .ok_or_else(|| "missing backing field".to_string())?;
                    let field_type = self.llvm_type(
                        return_type
                            .ok_or_else(|| "accessor getter has no return type".to_string())?,
                    )?;
                    let value = self
                        .builder
                        .build_load(field_type, field_pointer, "backing")
                        .map_err(|error| format!("cannot load backing: {error}"))?;
                    self.builder
                        .build_return(Some(&value))
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
                crate::sema::FunctionBody::BackingSet { owner, field_index } => {
                    let this_pointer = self
                        .current_this_slot
                        .ok_or_else(|| "accessor without this".to_string())?;
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let this = self
                        .builder
                        .build_load(pointer_type, this_pointer, "this")
                        .map_err(|error| format!("cannot load this: {error}"))?
                        .into_pointer_value();
                    let field_pointer = self
                        .struct_field_pointer(this, owner, field_index)?
                        .ok_or_else(|| "missing backing field".to_string())?;
                    let value = function
                        .get_nth_param(1)
                        .ok_or_else(|| "setter requires a value".to_string())?;
                    self.builder
                        .build_store(field_pointer, value)
                        .map_err(|error| format!("cannot store backing: {error}"))?;
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
            }
            if self
                .builder
                .get_insert_block()
                .is_some_and(|block| block.get_terminator().is_none())
            {
                if return_type.is_some() {
                    self.builder
                        .build_unreachable()
                        .map_err(|error| format!("cannot finish function: {error}"))?;
                } else {
                    self.builder
                        .build_return(None)
                        .map_err(|error| format!("cannot return: {error}"))?;
                }
            }
            if self.current_function_verbatim {
                // `optnone` keeps the verbatim function out of optimisation (§9.8).
                let attribute = self.context.create_string_attribute("optnone", "");
                function.add_attribute(inkwell::attributes::AttributeLoc::Function, attribute);
            }
        }
        Ok(())
    }

    fn generate_launcher(&mut self) -> Result<(), String> {
        let main_index = self
            .sema
            .functions
            .iter()
            .position(|function| function.name == "Main" && function.scope.is_empty())
            .ok_or_else(|| "no 'Main' function found".to_string())? as u32;
        let main_function = *self
            .functions
            .get(&main_index)
            .ok_or_else(|| "missing Main declaration".to_string())?;
        let (parameters, return_type) = {
            let info = &self.sema.functions[main_index as usize];
            (info.parameters.clone(), info.return_type)
        };

        let i32_type = self.context.i32_type();
        let launcher_type = i32_type.fn_type(&[], false);
        let launcher = self.module.add_function("main", launcher_type, None);
        let entry = self.context.append_basic_block(launcher, "entry");
        self.builder.position_at_end(entry);
        self.current_function = u32::MAX;
        self.current_return = None;
        self.local_slots.clear();
        self.loops.clear();
        // Initialize the static exception instances' class headers.
        let builtin_exceptions: Vec<(u32, GlobalValue<'ctx>)> = self
            .builtin_exceptions
            .iter()
            .map(|(index, global)| (*index, *global))
            .collect();
        for (index, global) in builtin_exceptions {
            let instance_struct = self.struct_type(index)?;
            let storage = global.as_pointer_value();
            let vtable = self.vtable_globals.get(&index).map_or_else(
                || self.context.ptr_type(AddressSpace::default()).const_zero(),
                |vtable| vtable.as_pointer_value(),
            );
            let typeinfo = self.typeinfo_globals.get(&index).map_or_else(
                || self.context.ptr_type(AddressSpace::default()).const_zero(),
                |typeinfo| typeinfo.as_pointer_value(),
            );
            for (field_index, header_value) in [vtable, typeinfo].into_iter().enumerate() {
                let pointer = self
                    .builder
                    .build_struct_gep(
                        instance_struct,
                        storage,
                        field_index as u32,
                        "exception_header",
                    )
                    .map_err(|error| format!("cannot initialize exception: {error}"))?;
                self.builder
                    .build_store(pointer, header_value)
                    .map_err(|error| format!("cannot initialize exception: {error}"))?;
            }
        }

        // Initialize the platform DefaultAllocator's static instance header.
        if let (Some(instance), Some(class_index)) = (
            self.default_allocator_instance,
            self.default_allocator_class,
        ) {
            let instance_struct = self.struct_type(class_index)?;
            let storage = instance.as_pointer_value();
            let pointer_type = self.context.ptr_type(AddressSpace::default());
            let vtable = self.vtable_globals.get(&class_index).map_or_else(
                || pointer_type.const_zero(),
                |vtable| vtable.as_pointer_value(),
            );
            let typeinfo = self.typeinfo_globals.get(&class_index).map_or_else(
                || pointer_type.const_zero(),
                |typeinfo| typeinfo.as_pointer_value(),
            );
            for (field_index, header_value) in [vtable, typeinfo].into_iter().enumerate() {
                let pointer = self
                    .builder
                    .build_struct_gep(
                        instance_struct,
                        storage,
                        field_index as u32,
                        "default_allocator_header",
                    )
                    .map_err(|error| format!("cannot initialize DefaultAllocator: {error}"))?;
                self.builder
                    .build_store(pointer, header_value)
                    .map_err(|error| format!("cannot initialize DefaultAllocator: {error}"))?;
            }
        }

        let initializers = self.launcher_initializers.clone();
        for global_index in initializers {
            let (init, global) = {
                let info = &self.sema.globals[global_index as usize];
                (info.init, self.globals.get(&global_index).copied())
            };
            if let (Some(init), Some(global)) = (init, global) {
                let value = self.gen_expr(init)?;
                self.builder
                    .build_store(global.as_pointer_value(), value)
                    .map_err(|error| format!("cannot initialize global: {error}"))?;
            }
        }

        let mut arguments = Vec::with_capacity(parameters.len());
        for parameter in &parameters {
            let value = if parameter.by_ref {
                self.context
                    .ptr_type(AddressSpace::default())
                    .const_zero()
                    .into()
            } else {
                self.zero_value(parameter.ty)?.into()
            };
            arguments.push(value);
        }
        let call = self
            .builder
            .build_call(main_function, &arguments, "main_call")
            .map_err(|error| format!("cannot call Main: {error}"))?;
        if let Some(convention) = self.sema.functions[main_index as usize].calling_convention {
            if let Some(cc) = llvm_calling_convention(convention) {
                call.set_call_convention(cc);
            }
        }
        let exit_value = match return_type {
            Some(ty) => {
                let value = match call.try_as_basic_value() {
                    ValueKind::Basic(value) => value,
                    ValueKind::Instruction(_) => {
                        return Err("Main did not produce a return value".to_string());
                    }
                };
                self.value_to_i32(value, ty)?
            }
            None => i32_type.const_zero(),
        };
        self.builder
            .build_return(Some(&exit_value))
            .map_err(|error| format!("cannot return from launcher: {error}"))?;
        Ok(())
    }

    fn value_to_i32(
        &self,
        value: BasicValueEnum<'ctx>,
        ty: TypeId,
    ) -> Result<IntValue<'ctx>, String> {
        let i32_type = self.context.i32_type();
        match self.sema.types.get(ty).clone() {
            Type::Integer { bytes, .. } => {
                let value = value.into_int_value();
                let bits = u32::from(bytes) * 8;
                if bits == 32 {
                    Ok(value)
                } else if bits < 32 {
                    self.builder
                        .build_int_z_extend(value, i32_type, "exit")
                        .map_err(|error| format!("cannot extend exit value: {error}"))
                } else {
                    self.builder
                        .build_int_truncate(value, i32_type, "exit")
                        .map_err(|error| format!("cannot truncate exit value: {error}"))
                }
            }
            Type::Boolean => {
                let value = value.into_int_value();
                self.builder
                    .build_int_z_extend(value, i32_type, "exit")
                    .map_err(|error| format!("cannot extend exit value: {error}"))
            }
            _ => Err("Main must return an integer, cardinal, boolean or nothing".to_string()),
        }
    }

    // -- statements --------------------------------------------------------

    fn gen_block_contents(&mut self, block: NodeId) -> Result<(), String> {
        let statements = match self.ast.node(block).kind.clone() {
            NodeKind::Block(statements) => statements,
            NodeKind::VerbatimBlock(inner) => {
                // Verbatim code must not be optimized away (§9.8): the enclosing
                // function gets the `optnone` attribute.
                self.current_function_verbatim = true;
                return self.gen_block_contents(inner);
            }
            _ => return Err("expected a block".to_string()),
        };
        for statement in statements {
            if self
                .builder
                .get_insert_block()
                .is_some_and(|block| block.get_terminator().is_some())
            {
                break;
            }
            self.gen_statement(statement)?;
        }
        // NOLAA auto-dispose insertion at the block's safe point (§12.2): only
        // when control can fall through, so the dispose is safe.
        if self
            .builder
            .get_insert_block()
            .is_some_and(|block| block.get_terminator().is_none())
        {
            if let Some(locals) = self.sema.auto_dispose.get(&block).cloned() {
                for local in locals {
                    self.gen_dispose_local(local)?;
                }
            }
        }
        Ok(())
    }

    fn gen_statement(&mut self, node: NodeId) -> Result<(), String> {
        self.gen_statement_inner(node)?;
        if let Some(locals) = self.sema.dispose_after.get(&node).cloned() {
            for local in locals {
                self.gen_dispose_local(local)?;
            }
        }
        Ok(())
    }

    fn gen_statement_inner(&mut self, node: NodeId) -> Result<(), String> {
        match self.ast.node(node).kind.clone() {
            NodeKind::Block(_) | NodeKind::VerbatimBlock(_) => self.gen_block_contents(node),
            NodeKind::Local(_) | NodeKind::Fixed(_) => self.gen_local_declaration(node),
            NodeKind::Heap(declaration) => self.gen_heap_statement(node, &declaration),
            NodeKind::Trap(statement) => self.gen_trap_statement(node, &statement),
            NodeKind::Throw(statement) => self.gen_throw_statement(&statement),
            NodeKind::Assembly(statement) => self.gen_assembly_statement(&statement),
            NodeKind::Dispose(statement) => self.gen_dispose_statement(&statement),
            NodeKind::Set(statement) => self.gen_set_statement(&statement),
            NodeKind::CompoundSet(statement) => self.gen_compound_set_statement(node, &statement),
            NodeKind::If(statement) => self.gen_if_statement(&statement),
            NodeKind::While(loop_statement) => self.gen_while_loop(&loop_statement),
            NodeKind::DoWhile(loop_statement) => {
                let condition = loop_statement.condition;
                let body = loop_statement.body;
                let label = loop_statement.label.clone();
                self.gen_do_while(&label, body, condition)
            }
            NodeKind::For(statement) => self.gen_for_statement(node, &statement),
            NodeKind::Match(statement) => self.gen_match_statement(node, &statement),
            NodeKind::Break(statement) => {
                let break_block = {
                    let target = self.find_loop(statement.label.as_deref())?;
                    target.break_block
                };
                // NOLAA: dispose heap units declared inside the loop body before
                // leaving it (§12.2).
                if let Some(locals) = self.sema.jump_dispose.get(&node).cloned() {
                    for local in locals {
                        self.gen_dispose_local(local)?;
                    }
                }
                self.builder
                    .build_unconditional_branch(break_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
                Ok(())
            }
            NodeKind::Continue(statement) => {
                let continue_block = {
                    let target = self.find_loop(statement.label.as_deref())?;
                    target.continue_block
                };
                if let Some(locals) = self.sema.jump_dispose.get(&node).cloned() {
                    for local in locals {
                        self.gen_dispose_local(local)?;
                    }
                }
                self.builder
                    .build_unconditional_branch(continue_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
                Ok(())
            }
            NodeKind::Return(statement) => self.gen_return_statement(node, &statement),
            NodeKind::ExpressionStmt(expression) => {
                self.gen_expr(expression)?;
                Ok(())
            }
            NodeKind::Use(_) => Ok(()),
            // Free accessor declarations have no run-time statement of their own;
            // their member functions are generated as functions (§3.8.2).
            NodeKind::Accessor(_) => Ok(()),
            NodeKind::CompileTimeBlock(block) => {
                // Blocks without run-time end products are not emitted (§11.4).
                if self.sema.compile_time_only_blocks.contains(&node) {
                    Ok(())
                } else {
                    self.gen_block_contents(block)
                }
            }
            NodeKind::CompileTimeIf(statement) => {
                let taken = self
                    .sema
                    .compile_time_conditions
                    .get(&node)
                    .copied()
                    .unwrap_or(false);
                if taken {
                    self.gen_block_contents(statement.then_block)
                } else if let Some(else_block) = statement.else_block {
                    self.gen_block_contents(else_block)
                } else {
                    Ok(())
                }
            }
            _ => Err("unsupported statement in code generation".to_string()),
        }
    }

    fn current_llvm_function(&self) -> Result<FunctionValue<'ctx>, String> {
        self.functions
            .get(&self.current_function)
            .copied()
            .ok_or_else(|| "no current function".to_string())
    }

    fn local_info(&self, local: u32) -> Option<crate::sema::LocalInfo> {
        let function = self.current_function;
        self.sema
            .functions
            .get(function as usize)?
            .locals
            .get(local as usize)
            .cloned()
    }

    fn builder_terminated(&self) -> bool {
        self.builder
            .get_insert_block()
            .is_some_and(|block| block.get_terminator().is_some())
    }

    fn type_key(&mut self, ty: TypeId) -> Result<PointerValue<'ctx>, String> {
        if let Some(global) = self.type_key_globals.get(&ty) {
            return Ok(global.as_pointer_value());
        }
        let index = self.type_key_globals.len();
        // Keys are laid out like type information so that catch matching can walk
        // them safely: every slot is null, so a class or interface walk stops
        // immediately instead of reading garbage (§5.10.4).
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let key_type = pointer_type.array_type(4);
        let global = self
            .module
            .add_global(key_type, None, &format!("nsc.typekey.{index}"));
        global.set_initializer(&key_type.const_zero());
        global.set_constant(true);
        self.type_key_globals.insert(ty, global);
        Ok(global.as_pointer_value())
    }

    /// Checks whether a thrown value's typeinfo matches a catch target type.
    fn emit_typeinfo_match(
        &mut self,
        typeinfo: PointerValue<'ctx>,
        target: TypeId,
    ) -> Result<IntValue<'ctx>, String> {
        let Type::Named(index) = self.sema.types.get(target).clone() else {
            let key = self.type_key(target)?;
            return self
                .builder
                .build_int_compare(IntPredicate::EQ, typeinfo, key, "catch_type")
                .map_err(|error| format!("cannot compare catch type: {error}"));
        };
        match self.sema.type_defs[index as usize].kind {
            TypeDefKind::Class => self.emit_class_from_typeinfo(typeinfo, index),
            TypeDefKind::Interface => self.emit_interface_from_typeinfo(typeinfo, index),
            _ => {
                let key = self.type_key(target)?;
                self.builder
                    .build_int_compare(IntPredicate::EQ, typeinfo, key, "catch_type")
                    .map_err(|error| format!("cannot compare catch type: {error}"))
            }
        }
    }

    /// Walks a typeinfo base chain looking for a class.
    fn emit_class_from_typeinfo(
        &mut self,
        typeinfo: PointerValue<'ctx>,
        target_index: u32,
    ) -> Result<IntValue<'ctx>, String> {
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let target = self
            .typeinfo_globals
            .get(&target_index)
            .ok_or_else(|| "missing target type information".to_string())?
            .as_pointer_value();
        let current_slot = self
            .builder
            .build_alloca(pointer_type, "catch_current")
            .map_err(|error| format!("cannot allocate catch state: {error}"))?;
        self.builder
            .build_store(current_slot, typeinfo)
            .map_err(|error| format!("cannot store catch state: {error}"))?;
        let result_slot = self
            .builder
            .build_alloca(self.context.bool_type(), "catch_result")
            .map_err(|error| format!("cannot allocate catch result: {error}"))?;
        self.builder
            .build_store(result_slot, self.context.bool_type().const_zero())
            .map_err(|error| format!("cannot store catch result: {error}"))?;
        let function = self.current_llvm_function()?;
        let loop_block = self.context.append_basic_block(function, "catch_loop");
        let true_block = self.context.append_basic_block(function, "catch_true");
        let end_block = self.context.append_basic_block(function, "catch_end");
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(loop_block);
        let current = self
            .builder
            .build_load(pointer_type, current_slot, "current")
            .map_err(|error| format!("cannot load catch state: {error}"))?
            .into_pointer_value();
        let is_null = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                current,
                pointer_type.const_zero(),
                "catch_null",
            )
            .map_err(|error| format!("cannot compare catch state: {error}"))?;
        let check_block = self.context.append_basic_block(function, "catch_check");
        self.builder
            .build_conditional_branch(is_null, end_block, check_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(check_block);
        let matches = self
            .builder
            .build_int_compare(IntPredicate::EQ, current, target, "catch_match")
            .map_err(|error| format!("cannot compare catch type: {error}"))?;
        let next_block = self.context.append_basic_block(function, "catch_next");
        self.builder
            .build_conditional_branch(matches, true_block, next_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(next_block);
        let base = self.load_pointer_at(current, self.pointer_byte_offset(1))?;
        self.builder
            .build_store(current_slot, base)
            .map_err(|error| format!("cannot store catch state: {error}"))?;
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(true_block);
        self.builder
            .build_store(result_slot, self.context.bool_type().const_int(1, false))
            .map_err(|error| format!("cannot store catch result: {error}"))?;
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end_block);
        Ok(self
            .builder
            .build_load(self.context.bool_type(), result_slot, "catch_result")
            .map_err(|error| format!("cannot load catch result: {error}"))?
            .into_int_value())
    }

    fn emit_abort(&mut self) -> Result<(), String> {
        let abort = self.module.get_function("abort").unwrap_or_else(|| {
            let signature = self.context.void_type().fn_type(&[], false);
            self.module.add_function("abort", signature, None)
        });
        self.builder
            .build_call(abort, &[], "")
            .map_err(|error| format!("cannot call abort: {error}"))?;
        self.builder
            .build_unreachable()
            .map_err(|error| format!("cannot terminate: {error}"))?;
        Ok(())
    }

    /// Propagates the exception in `exception_slot` to the next outer body trap,
    /// or terminates the program (§5.10.1-7).
    fn emit_outer_dispatch(&mut self, exception_slot: PointerValue<'ctx>) -> Result<(), String> {
        let outer = self
            .trap_stack
            .iter()
            .rev()
            .find(|frame| !frame.is_handler)
            .map(|frame| (frame.exception_slot, frame.dispatch));
        let Some((outer_slot, outer_dispatch)) = outer else {
            return self.emit_abort();
        };
        let typeinfo = self.load_pointer_at(exception_slot, 0)?;
        let payload = self.load_pointer_at(exception_slot, self.pointer_byte_offset(1))?;
        let typeinfo_slot =
            self.address_with_size(outer_slot, 1, self.context.i64_type().const_zero())?;
        let payload_slot = self.address_with_size(
            outer_slot,
            1,
            self.context
                .i64_type()
                .const_int(self.pointer_byte_offset(1), false),
        )?;
        self.builder
            .build_store(typeinfo_slot, typeinfo)
            .map_err(|error| format!("cannot propagate exception: {error}"))?;
        self.builder
            .build_store(payload_slot, payload)
            .map_err(|error| format!("cannot propagate exception: {error}"))?;
        self.builder
            .build_unconditional_branch(outer_dispatch)
            .map_err(|error| format!("cannot propagate exception: {error}"))?;
        Ok(())
    }

    fn gen_trap_statement(
        &mut self,
        node: NodeId,
        statement: &crate::ast::TrapStmt,
    ) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let exception_type = self
            .context
            .struct_type(&[pointer_type.into(), pointer_type.into()], false);
        let exception_slot = self
            .builder
            .build_alloca(exception_type, "exception")
            .map_err(|error| format!("cannot allocate exception: {error}"))?;
        let dispatch = self.context.append_basic_block(function, "trap_dispatch");
        let after_body = self.context.append_basic_block(function, "trap_after_body");
        let end = self.context.append_basic_block(function, "trap_end");
        let finally_blocks = statement.finally.map(|finally| {
            (
                finally,
                self.context.append_basic_block(function, "trap_finally"),
                self.context
                    .append_basic_block(function, "trap_finally_propagate"),
            )
        });
        self.trap_stack.push(TrapFrame {
            exception_slot,
            dispatch,
            is_handler: false,
            finally_propagate: None,
        });
        self.gen_block_contents(statement.body)?;
        self.trap_stack.pop();
        if !self.builder_terminated() {
            self.builder
                .build_unconditional_branch(after_body)
                .map_err(|error| format!("cannot branch: {error}"))?;
        }
        self.builder.position_at_end(after_body);
        if let Some((finally, normal, _)) = finally_blocks {
            self.builder
                .build_unconditional_branch(normal)
                .map_err(|error| format!("cannot branch: {error}"))?;
            self.builder.position_at_end(normal);
            self.gen_block_contents(finally)?;
            if !self.builder_terminated() {
                self.builder
                    .build_unconditional_branch(end)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
        } else {
            self.builder
                .build_unconditional_branch(end)
                .map_err(|error| format!("cannot branch: {error}"))?;
        }
        let catches = self
            .sema
            .trap_catches
            .get(&node)
            .cloned()
            .unwrap_or_default();
        let mut check_block = dispatch;
        for catch in &catches {
            let catch_block = self.context.append_basic_block(function, "trap_catch");
            let next_block = self.context.append_basic_block(function, "trap_check");
            self.builder.position_at_end(check_block);
            if catch.wildcard {
                self.builder
                    .build_unconditional_branch(catch_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            } else if let Some(target) = catch.ty {
                let typeinfo = self
                    .load_pointer_at(exception_slot, 0)?
                    .into_pointer_value();
                let condition = self.emit_typeinfo_match(typeinfo, target)?;
                self.builder
                    .build_conditional_branch(condition, catch_block, next_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            } else {
                self.builder
                    .build_unconditional_branch(next_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
            self.builder.position_at_end(catch_block);
            if let Some(binding) = catch.binding {
                let slot = *self
                    .local_slots
                    .get(&binding)
                    .ok_or_else(|| "missing catch binding slot".to_string())?;
                let payload = self
                    .load_pointer_at(exception_slot, self.pointer_byte_offset(1))?
                    .into_pointer_value();
                let target = catch.ty.ok_or_else(|| "catch type missing".to_string())?;
                let is_reference = matches!(self.sema.types.get(target), Type::Named(index) if matches!(self.sema.type_defs[*index as usize].kind, TypeDefKind::Class | TypeDefKind::Interface));
                if is_reference {
                    self.builder
                        .build_store(slot, payload)
                        .map_err(|error| format!("cannot bind exception: {error}"))?;
                } else {
                    let llvm_type = self.llvm_type(target)?;
                    let value = self
                        .builder
                        .build_load(llvm_type, payload, "catch_value")
                        .map_err(|error| format!("cannot load exception: {error}"))?;
                    self.builder
                        .build_store(slot, value)
                        .map_err(|error| format!("cannot bind exception: {error}"))?;
                }
            }
            self.trap_stack.push(TrapFrame {
                exception_slot,
                dispatch,
                is_handler: true,
                finally_propagate: finally_blocks.map(|(_, _, propagate)| propagate),
            });
            self.gen_block_contents(catch.body)?;
            self.trap_stack.pop();
            if !self.builder_terminated() {
                match finally_blocks {
                    Some((_, normal, _)) => self
                        .builder
                        .build_unconditional_branch(normal)
                        .map_err(|error| format!("cannot branch: {error}"))?,
                    None => self
                        .builder
                        .build_unconditional_branch(end)
                        .map_err(|error| format!("cannot branch: {error}"))?,
                };
            }
            check_block = next_block;
        }
        self.builder.position_at_end(check_block);
        match finally_blocks {
            Some((finally, _, propagate)) => {
                self.builder
                    .build_unconditional_branch(propagate)
                    .map_err(|error| format!("cannot branch: {error}"))?;
                self.builder.position_at_end(propagate);
                self.gen_block_contents(finally)?;
                if !self.builder_terminated() {
                    self.emit_outer_dispatch(exception_slot)?;
                }
            }
            None => self.emit_outer_dispatch(exception_slot)?,
        }
        self.builder.position_at_end(end);
        Ok(())
    }

    fn gen_throw_statement(&mut self, statement: &crate::ast::ThrowStmt) -> Result<(), String> {
        let value = self.gen_expr(statement.value)?;
        let ty = self.type_of(statement.value);
        self.emit_throw_value(value, ty)
    }

    /// Stores a thrown value into a trap's exception slot.
    fn emit_throw_store(
        &mut self,
        value: BasicValueEnum<'ctx>,
        ty: TypeId,
        exception_slot: PointerValue<'ctx>,
    ) -> Result<(), String> {
        let (typeinfo, payload) = match self.sema.types.get(ty).clone() {
            Type::Named(index)
                if matches!(
                    self.sema.type_defs[index as usize].kind,
                    TypeDefKind::Class | TypeDefKind::Interface
                ) =>
            {
                let instance = value.into_pointer_value();
                let typeinfo = self
                    .load_pointer_at(instance, self.pointer_byte_offset(1))?
                    .into_pointer_value();
                (typeinfo, instance)
            }
            _ => {
                let llvm_type = self.llvm_type(ty)?;
                let spill = self
                    .builder
                    .build_alloca(llvm_type, "throw_value")
                    .map_err(|error| format!("cannot allocate thrown value: {error}"))?;
                self.builder
                    .build_store(spill, value)
                    .map_err(|error| format!("cannot store thrown value: {error}"))?;
                (self.type_key(ty)?, spill)
            }
        };
        let typeinfo_slot =
            self.address_with_size(exception_slot, 1, self.context.i64_type().const_zero())?;
        let payload_slot = self.address_with_size(
            exception_slot,
            1,
            self.context
                .i64_type()
                .const_int(self.pointer_byte_offset(1), false),
        )?;
        self.builder
            .build_store(typeinfo_slot, typeinfo)
            .map_err(|error| format!("cannot store exception: {error}"))?;
        self.builder
            .build_store(payload_slot, payload)
            .map_err(|error| format!("cannot store exception: {error}"))?;
        Ok(())
    }

    /// Emits a throw of `value` (of static type `ty`) to the nearest enclosing
    /// non-handler trap frame (§5.10.3).
    fn emit_throw_value(&mut self, value: BasicValueEnum<'ctx>, ty: TypeId) -> Result<(), String> {
        // A throw inside a catch handler first runs that trap's finally block
        // (Beta 1.1 §5.12.1), then propagates to the outer trap.
        if let Some(frame) = self.trap_stack.last() {
            if frame.is_handler {
                if let Some(target) = frame.finally_propagate {
                    self.emit_throw_store(value, ty, frame.exception_slot)?;
                    self.builder
                        .build_unconditional_branch(target)
                        .map_err(|error| format!("cannot run finally: {error}"))?;
                    let dead = self
                        .context
                        .append_basic_block(self.current_llvm_function()?, "throw_dead");
                    self.builder.position_at_end(dead);
                    return Ok(());
                }
            }
        }
        let frame_index = self.trap_stack.iter().rposition(|frame| !frame.is_handler);
        let Some(frame_index) = frame_index else {
            // No enclosing trap: the exception is unhandled and terminates the
            // program (§5.10.1-7).
            return self.emit_abort();
        };
        let (exception_slot, dispatch) = {
            let frame = &self.trap_stack[frame_index];
            (frame.exception_slot, frame.dispatch)
        };
        self.emit_throw_store(value, ty, exception_slot)?;
        self.builder
            .build_unconditional_branch(dispatch)
            .map_err(|error| format!("cannot transfer exception: {error}"))?;
        let dead = self
            .context
            .append_basic_block(self.current_llvm_function()?, "throw_dead");
        self.builder.position_at_end(dead);
        Ok(())
    }

    /// Finds a Built-In Library interface type and one of its methods by name.
    fn builtin_interface_method(
        &self,
        interface_name: &str,
        method_name: &str,
    ) -> Option<(u32, u32)> {
        let index = self
            .sema
            .type_defs
            .iter()
            .position(|definition| definition.qualified_name == interface_name)?
            as u32;
        let method = *self.sema.type_defs[index as usize]
            .methods
            .get(method_name)?
            .first()?;
        Some((index, method))
    }

    /// Writes the class instance header (vtable, typeinfo) into `storage`
    /// (§3.7.1). Structures and enums have no header.
    fn emit_instance_header(
        &mut self,
        ty: TypeId,
        storage: PointerValue<'ctx>,
    ) -> Result<(), String> {
        let Type::Named(index) = self.sema.types.get(ty).clone() else {
            return Ok(());
        };
        if self.sema.type_defs[index as usize].kind != TypeDefKind::Class {
            return Ok(());
        }
        let instance_struct = self.struct_type(index)?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let vtable_pointer = self
            .vtable_globals
            .get(&index)
            .map(|global| global.as_pointer_value())
            .unwrap_or_else(|| pointer_type.const_zero());
        let typeinfo_pointer = self
            .typeinfo_globals
            .get(&index)
            .map(|global| global.as_pointer_value())
            .unwrap_or_else(|| pointer_type.const_zero());
        for (field_index, header_value) in
            [vtable_pointer, typeinfo_pointer].into_iter().enumerate()
        {
            let pointer = self
                .builder
                .build_struct_gep(instance_struct, storage, field_index as u32, "header")
                .map_err(|error| format!("cannot initialize header: {error}"))?;
            self.builder
                .build_store(pointer, header_value)
                .map_err(|error| format!("cannot initialize header: {error}"))?;
        }
        Ok(())
    }

    /// Calls an allocator's `Allocate` and returns the allocated pointer
    /// (§5.6, Draft 1.173). Allocation failure is handled inside the allocator
    /// by calling `Terminate`; no failure value is returned.
    fn gen_allocator_allocate(
        &mut self,
        allocator: PointerValue<'ctx>,
        size: u64,
        alignment: u64,
    ) -> Result<PointerValue<'ctx>, String> {
        let (interface_index, method) = self
            .builtin_interface_method("IAllocator", "Allocate")
            .ok_or_else(|| "IAllocator.Allocate is missing".to_string())?;
        let arguments = vec![
            allocator.into(),
            self.context.i64_type().const_int(size, false).into(),
            self.context
                .i64_type()
                .const_int(alignment.max(1), false)
                .into(),
        ];
        let call = self.gen_interface_call(allocator, interface_index, method, &arguments)?;
        match call.try_as_basic_value() {
            ValueKind::Basic(value) => Ok(value.into_pointer_value()),
            ValueKind::Instruction(_) => Err("Allocate produced no pointer".to_string()),
        }
    }

    /// Loads the platform `DefaultAllocator` value (§5.4).
    fn load_default_allocator(&mut self) -> Result<PointerValue<'ctx>, String> {
        let index = self
            .sema
            .default_allocator_global
            .ok_or_else(|| "no DefaultAllocator is available".to_string())?;
        let global = *self
            .globals
            .get(&index)
            .ok_or_else(|| "missing DefaultAllocator storage".to_string())?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        Ok(self
            .builder
            .build_load(pointer_type, global.as_pointer_value(), "default_allocator")
            .map_err(|error| format!("cannot load DefaultAllocator: {error}"))?
            .into_pointer_value())
    }

    fn gen_heap_statement(
        &mut self,
        node: NodeId,
        declaration: &crate::ast::HeapDecl,
    ) -> Result<(), String> {
        let Some(local) = self
            .sema
            .local_declarations
            .get(&node)
            .and_then(|locals| locals.first().copied())
        else {
            return Err("missing heap local".to_string());
        };
        let info = self
            .local_info(local)
            .ok_or_else(|| "missing heap information".to_string())?;
        if self.type_has_compile_time_side_effects(info.ty, "Destruct") {
            return Err(
                "cannot dispose this type at runtime: its destructor writes outer compile-time variables (§11.4/§11.8)"
                    .to_string(),
            );
        }
        let slot = *self
            .local_slots
            .get(&local)
            .ok_or_else(|| "missing heap slot".to_string())?;
        let instance_type = match self.sema.types.get(info.ty).clone() {
            Type::Named(index)
                if matches!(
                    self.sema.type_defs[index as usize].kind,
                    TypeDefKind::Structure | TypeDefKind::Class
                ) =>
            {
                self.instance_llvm_type(info.ty)?
            }
            _ => self.llvm_type(info.ty)?,
        };
        let size = self.instance_size(info.ty);
        // An explicit allocator expression allocates through IAllocator (§5.4);
        // otherwise the platform allocator is used.
        let mut explicit_allocator_value = None;
        let storage = if let Some(allocator_node) = self.sema.heap_allocators.get(&node).copied() {
            let allocator = self.gen_expr(allocator_node)?.into_pointer_value();
            explicit_allocator_value = Some(allocator);
            let alignment = self.sema.size_align(info.ty).1;
            self.gen_allocator_allocate(allocator, size, alignment)?
        } else if self.sema.heap_default_allocator.contains(&node) {
            let allocator = self.load_default_allocator()?;
            let alignment = self.sema.size_align(info.ty).1;
            self.gen_allocator_allocate(allocator, size, alignment)?
        } else {
            let malloc = self
                .malloc_fn
                .ok_or_else(|| "malloc is not declared".to_string())?;
            let size_value = self.context.i64_type().const_int(size, false);
            let call = self
                .builder
                .build_call(malloc, &[size_value.into()], "allocate")
                .map_err(|error| format!("cannot allocate: {error}"))?;
            match call.try_as_basic_value() {
                ValueKind::Basic(value) => value.into_pointer_value(),
                ValueKind::Instruction(_) => {
                    return Err("allocation produced no pointer".to_string())
                }
            }
        };
        let zero: BasicValueEnum<'ctx> = match instance_type {
            BasicTypeEnum::IntType(int_type) => int_type.const_zero().into(),
            BasicTypeEnum::FloatType(float_type) => float_type.const_zero().into(),
            BasicTypeEnum::PointerType(pointer_type) => pointer_type.const_zero().into(),
            BasicTypeEnum::ArrayType(array_type) => array_type.const_zero().into(),
            BasicTypeEnum::StructType(struct_type) => struct_type.const_zero().into(),
            _ => return Err("cannot zero-initialize heap storage".to_string()),
        };
        self.builder
            .build_store(storage, zero)
            .map_err(|error| format!("cannot initialize heap storage: {error}"))?;
        // Heap-allocated class instances need their vtable/typeinfo header just
        // like stack-constructed ones, or interface/virtual dispatch crashes.
        self.emit_instance_header(info.ty, storage)?;
        if let Some(allocator) = explicit_allocator_value {
            // Classes carry the allocator in the third header slot so a returned
            // reference can be disposed by its caller (§5.4).
            if let Type::Named(index) = self.sema.types.get(info.ty) {
                if matches!(
                    self.sema.type_defs[*index as usize].kind,
                    TypeDefKind::Class | TypeDefKind::Interface
                ) {
                    let instance_struct = self.instance_llvm_type(info.ty)?;
                    let pointer = self
                        .builder
                        .build_struct_gep(instance_struct, storage, 2, "heap_allocator_header")
                        .map_err(|error| format!("cannot locate allocator header: {error}"))?;
                    self.builder
                        .build_store(pointer, allocator)
                        .map_err(|error| format!("cannot store allocator header: {error}"))?;
                }
            }
        }
        if let Some(initializer) = declaration.init {
            let is_construction = matches!(
                self.sema.resolutions[initializer as usize],
                Some(Resolution::Construct { .. })
                    | Some(Resolution::ConstructVariant { .. })
                    | Some(Resolution::ConstructUnion { .. })
            );
            if is_construction {
                match self.sema.resolutions[initializer as usize].clone() {
                    Some(Resolution::Construct { .. }) => {
                        self.gen_construct_into(initializer, storage)?;
                    }
                    _ => self.gen_member_construction_into(initializer, storage)?,
                }
            } else {
                let value = self.gen_expr(initializer)?;
                self.builder
                    .build_store(storage, value)
                    .map_err(|error| format!("cannot initialize heap storage: {error}"))?;
            }
        }
        self.builder
            .build_store(slot, storage)
            .map_err(|error| format!("cannot store heap pointer: {error}"))?;
        Ok(())
    }

    fn gen_coalesce_expr(
        &mut self,
        node: NodeId,
        coalesce: &crate::ast::CoalesceExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let info = *self
            .sema
            .coalesce
            .get(&node)
            .ok_or_else(|| "missing coalescing information".to_string())?;
        let Type::Named(index) = self.sema.types.get(info.decision_type).clone() else {
            return Err("coalescing requires a variant decision".to_string());
        };
        let (tag_type, payload_offset) = {
            let definition = &self.sema.type_defs[index as usize];
            (
                definition
                    .tag_type
                    .ok_or_else(|| "decision variant has no tag type".to_string())?,
                definition.payload_offset,
            )
        };
        let decision_llvm = self.instance_llvm_type(info.decision_type)?;
        // A user-defined `operator ??` produces the decision value; otherwise the
        // operand itself is the decision.
        let value = match info.operator {
            Some(method) => self.gen_operator_call_nodes(method, &[coalesce.value])?,
            None => self.gen_expr(coalesce.value)?,
        };
        let decision_slot = self
            .builder
            .build_alloca(decision_llvm, "decision")
            .map_err(|error| format!("cannot allocate decision: {error}"))?;
        self.builder
            .build_store(decision_slot, value)
            .map_err(|error| format!("cannot store decision: {error}"))?;
        let result_type = info.result_type;
        let result_llvm = if result_type == TypeId::VOID {
            self.context.i8_type().into()
        } else {
            self.llvm_type(result_type)?
        };
        let result_slot = self
            .builder
            .build_alloca(result_llvm, "coalesced")
            .map_err(|error| format!("cannot allocate coalesced value: {error}"))?;
        let tag_llvm = self.llvm_type(tag_type)?.into_int_type();
        let tag_address =
            self.address_with_size(decision_slot, 1, self.context.i64_type().const_zero())?;
        let tag = self
            .builder
            .build_load(tag_llvm, tag_address, "decision_tag")
            .map_err(|error| format!("cannot read decision: {error}"))?
            .into_int_value();
        let is_value = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                tag,
                tag_llvm.const_int(u64::from(info.value_state), false),
                "is_value",
            )
            .map_err(|error| format!("cannot compare decision: {error}"))?;
        let function = self.current_llvm_function()?;
        let value_block = self.context.append_basic_block(function, "coalesce_value");
        let alternative_block = self
            .context
            .append_basic_block(function, "coalesce_alternative");
        let end_block = self.context.append_basic_block(function, "coalesce_end");
        self.builder
            .build_conditional_branch(is_value, value_block, alternative_block)
            .map_err(|error| format!("cannot branch: {error}"))?;

        self.builder.position_at_end(value_block);
        if result_type == TypeId::VOID {
            self.builder
                .build_store(result_slot, self.context.i8_type().const_zero())
                .map_err(|error| format!("cannot store coalesced value: {error}"))?;
        } else {
            let payload_address = self.address_with_size(
                decision_slot,
                1,
                self.context.i64_type().const_int(payload_offset, false),
            )?;
            let payload = self
                .builder
                .build_load(result_llvm, payload_address, "coalesce_payload")
                .map_err(|error| format!("cannot load payload: {error}"))?;
            self.builder
                .build_store(result_slot, payload)
                .map_err(|error| format!("cannot store coalesced value: {error}"))?;
        }
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;

        self.builder.position_at_end(alternative_block);
        let mut terminated = false;
        match &coalesce.alternative {
            CoalescingAlternative::Expression(expression) => {
                let alternative = self.gen_expr(*expression)?;
                if result_type != TypeId::VOID {
                    self.builder
                        .build_store(result_slot, alternative)
                        .map_err(|error| format!("cannot store coalesced value: {error}"))?;
                }
            }
            CoalescingAlternative::Throw(exception) => {
                match exception {
                    Some(expression) => {
                        let value = self.gen_expr(*expression)?;
                        let ty = self.type_of(*expression);
                        self.emit_throw_value(value, ty)?;
                    }
                    None => {
                        let payload_address = self.address_with_size(
                            decision_slot,
                            1,
                            self.context.i64_type().const_int(payload_offset, false),
                        )?;
                        let alternative_llvm = self.llvm_type(info.alternative_type)?;
                        let payload = self
                            .builder
                            .build_load(alternative_llvm, payload_address, "alternative")
                            .map_err(|error| format!("cannot load alternative: {error}"))?;
                        self.emit_throw_value(payload, info.alternative_type)?;
                    }
                }
                // The throw branch never reaches the merge block; terminate the
                // dead block so the module stays well formed.
                self.builder
                    .build_unreachable()
                    .map_err(|error| format!("cannot terminate throw: {error}"))?;
                terminated = true;
            }
            CoalescingAlternative::Return(value) => {
                match value {
                    Some(expression) => {
                        let value = self.gen_expr(*expression)?;
                        self.builder
                            .build_return(Some(&value))
                            .map_err(|error| format!("cannot return: {error}"))?;
                    }
                    None => {
                        let decision = self
                            .builder
                            .build_load(decision_llvm, decision_slot, "decision_value")
                            .map_err(|error| format!("cannot load decision: {error}"))?;
                        self.builder
                            .build_return(Some(&decision))
                            .map_err(|error| format!("cannot return: {error}"))?;
                    }
                }
                terminated = true;
            }
        }
        if !terminated {
            self.builder
                .build_unconditional_branch(end_block)
                .map_err(|error| format!("cannot branch: {error}"))?;
        }
        self.builder.position_at_end(end_block);
        if result_type == TypeId::VOID {
            Ok(self.context.i8_type().const_zero().into())
        } else {
            self.builder
                .build_load(result_llvm, result_slot, "coalesce_result")
                .map_err(|error| format!("cannot load coalesced value: {error}"))
        }
    }

    /// All target registers assumed clobbered by an operand-free unannotated
    /// assembly block (§5.2). Blocks with operands cannot list every register:
    /// LLVM needs registers free for its own operand allocation.
    fn all_register_clobbers(target: &str) -> Vec<&'static str> {
        if target.starts_with("x86_64") {
            vec![
                "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp", "r8", "r9", "r10", "r11", "r12",
                "r13", "r14", "r15", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6",
                "xmm7", "xmm8", "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15",
            ]
        } else if target.starts_with("i686")
            || target.starts_with("i386")
            || target.starts_with("i486")
            || target.starts_with("i586")
        {
            vec!["eax", "ebx", "ecx", "edx", "esi", "edi", "ebp"]
        } else if target.starts_with("aarch64") || target.starts_with("arm64") {
            vec![
                "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12",
                "x13", "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24",
                "x25", "x26", "x27", "x28", "x29", "x30",
            ]
        } else if target.starts_with("arm") {
            vec![
                "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11", "r12",
                "lr",
            ]
        } else if target.starts_with("riscv64") || target.starts_with("riscv32") {
            vec![
                "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
                "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25",
                "x26", "x27", "x28", "x29", "x30", "x31",
            ]
        } else {
            Vec::new()
        }
    }

    /// Registers usable as pinned asm operands, so the remaining registers can
    /// all be declared clobbered for an unannotated operand block.
    fn pinned_asm_registers(target: &str) -> Option<Vec<&'static str>> {
        if target.starts_with("x86_64") {
            Some(vec![
                "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
                "r14", "r15",
            ])
        } else if target.starts_with("i686")
            || target.starts_with("i386")
            || target.starts_with("i486")
            || target.starts_with("i586")
        {
            Some(vec!["eax", "ebx", "ecx", "edx", "esi", "edi"])
        } else if target.starts_with("aarch64") || target.starts_with("arm64") {
            Some(
                [
                    "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11",
                    "x12", "x13", "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22",
                    "x23", "x24", "x25", "x26", "x27", "x28", "x29", "x30",
                ]
                .to_vec(),
            )
        } else if target.starts_with("arm") {
            Some(
                [
                    "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11",
                ]
                .to_vec(),
            )
        } else if target.starts_with("riscv64") || target.starts_with("riscv32") {
            Some(
                [
                    "x1", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
                    "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24",
                    "x25", "x26", "x27", "x28", "x29", "x30", "x31",
                ]
                .to_vec(),
            )
        } else {
            None
        }
    }

    /// Pinned floating-point/vector registers for unannotated asm operands.
    fn pinned_asm_float_registers(target: &str) -> Option<Vec<&'static str>> {
        if target.starts_with("x86_64")
            || target.starts_with("i386")
            || target.starts_with("i486")
            || target.starts_with("i586")
            || target.starts_with("i686")
        {
            Some(vec![
                "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8", "xmm9",
                "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15",
            ])
        } else if target.starts_with("aarch64") || target.starts_with("arm64") {
            Some(
                (0..32)
                    .map(|index| {
                        // Leaked once for the compiler process lifetime.
                        let name = format!("v{index}");
                        Box::leak(name.into_boxed_str()) as &'static str
                    })
                    .collect(),
            )
        } else if target.starts_with("arm") {
            Some(
                (0..32)
                    .map(|index| {
                        let name = format!("s{index}");
                        Box::leak(name.into_boxed_str()) as &'static str
                    })
                    .collect(),
            )
        } else if target.starts_with("riscv64") || target.starts_with("riscv32") {
            Some(
                (0..32)
                    .map(|index| {
                        let name = format!("f{index}");
                        Box::leak(name.into_boxed_str()) as &'static str
                    })
                    .collect(),
            )
        } else {
            None
        }
    }

    /// Lowers an inline-assembly statement (§5.2) to an LLVM `call asm`.
    /// Lowers an unannotated operand block by pinning every operand to a fixed
    /// register and declaring every other target register clobbered (§5.2).
    fn gen_pinned_assembly(
        &mut self,
        statement: &AssemblyStmt,
        registers: &[&'static str],
        float_registers: &[&'static str],
    ) -> Result<(), String> {
        struct PinnedOperand<'ctx> {
            direction: AssemblyDirection,
            ty: BasicTypeEnum<'ctx>,
            pointer: Option<PointerValue<'ctx>>,
            value: Option<BasicValueEnum<'ctx>>,
            register: &'static str,
        }
        let mut operands: Vec<PinnedOperand<'ctx>> = Vec::new();
        let mut used_registers: std::collections::HashSet<&'static str> =
            std::collections::HashSet::new();
        let mut register_index = 0usize;
        let mut float_register_index = 0usize;
        for segment in &statement.segments {
            let AssemblySegment::Placeholder {
                expression,
                direction,
            } = segment
            else {
                continue;
            };
            let ty = self
                .sema
                .node_types
                .get(*expression as usize)
                .copied()
                .flatten()
                .ok_or_else(|| "missing assembly operand type".to_string())?;
            let llvm_ty = self.llvm_type(ty)?;
            let register = if matches!(llvm_ty, BasicTypeEnum::FloatType(_)) {
                while float_register_index < float_registers.len()
                    && used_registers.contains(float_registers[float_register_index])
                {
                    float_register_index += 1;
                }
                let Some(register) = float_registers.get(float_register_index).copied() else {
                    return Err("no free floating-point assembly register".to_string());
                };
                float_register_index += 1;
                register
            } else {
                while register_index < registers.len()
                    && used_registers.contains(registers[register_index])
                {
                    register_index += 1;
                }
                let Some(register) = registers.get(register_index).copied() else {
                    return Err("no free general-purpose assembly register".to_string());
                };
                register_index += 1;
                register
            };
            used_registers.insert(register);
            let (pointer, value) = match direction {
                AssemblyDirection::In => (None, Some(self.gen_expr(*expression)?)),
                AssemblyDirection::Out => {
                    let pointer = self
                        .gen_lvalue(*expression)?
                        .ok_or_else(|| "assembly output is not addressable".to_string())?;
                    (Some(pointer), None)
                }
                AssemblyDirection::ReadWrite => {
                    let pointer = self
                        .gen_lvalue(*expression)?
                        .ok_or_else(|| "assembly operand is not addressable".to_string())?;
                    let value = self
                        .builder
                        .build_load(llvm_ty, pointer, "asm_input")
                        .map_err(|error| format!("cannot load assembly operand: {error}"))?;
                    (Some(pointer), Some(value))
                }
            };
            operands.push(PinnedOperand {
                direction: *direction,
                ty: llvm_ty,
                pointer,
                value,
                register,
            });
        }
        let output_types: Vec<BasicTypeEnum<'ctx>> =
            operands.iter().map(|operand| operand.ty).collect();
        let mut constraints: Vec<String> = operands
            .iter()
            .map(|operand| format!("={{{}}}", operand.register))
            .collect();
        let mut args: Vec<BasicMetadataValueEnum<'ctx>> = Vec::new();
        let mut arg_types: Vec<BasicMetadataTypeEnum<'ctx>> = Vec::new();
        for (index, operand) in operands.iter().enumerate() {
            if let Some(value) = operand.value {
                constraints.push(index.to_string());
                args.push(value.into());
                arg_types.push(value.get_type().into());
            }
        }
        let target = self.options.target.as_deref().unwrap_or(crate::HOST_TRIPLE);
        constraints.push("~{memory}".to_string());
        constraints.push("~{cc}".to_string());
        constraints.push("~{flags}".to_string());
        constraints.push("~{fpsr}".to_string());
        constraints.push("~{dirflag}".to_string());
        for register in Self::all_register_clobbers(target)
            .into_iter()
            .chain(float_registers.iter().copied())
        {
            if !operands.iter().any(|operand| operand.register == register) {
                constraints.push(format!("~{{{register}}}"));
            }
        }
        let output_type: Option<BasicTypeEnum<'ctx>> = match output_types.len() {
            0 => None,
            1 => Some(output_types[0]),
            _ => Some(self.context.struct_type(&output_types, false).into()),
        };
        let function_type = match output_type {
            Some(ty) => ty.fn_type(&arg_types, false),
            None => self.context.void_type().fn_type(&arg_types, false),
        };
        let mut assembly = String::new();
        let mut placeholder = 0usize;
        for segment in &statement.segments {
            match segment {
                AssemblySegment::Text(text) => assembly.push_str(text),
                AssemblySegment::Placeholder { .. } => {
                    assembly.push('$');
                    assembly.push_str(&placeholder.to_string());
                    placeholder += 1;
                }
            }
        }
        let dialect = if target.starts_with("x86_64")
            || target.starts_with("i386")
            || target.starts_with("i486")
            || target.starts_with("i586")
            || target.starts_with("i686")
        {
            Some(InlineAsmDialect::Intel)
        } else {
            None
        };
        let asm_pointer = self.context.create_inline_asm(
            function_type,
            assembly,
            constraints.join(","),
            true,
            false,
            dialect,
            false,
        );
        let call = self
            .builder
            .build_indirect_call(function_type, asm_pointer, &args, "asm")
            .map_err(|error| format!("cannot emit inline assembly: {error}"))?;
        let Some(value) = call.try_as_basic_value().basic() else {
            return Ok(());
        };
        let output_values: Vec<BasicValueEnum<'ctx>> = if operands.len() == 1 {
            vec![value]
        } else {
            let BasicValueEnum::StructValue(struct_value) = value else {
                return Err("inline assembly returned an unexpected value".to_string());
            };
            (0..operands.len())
                .map(|index| {
                    self.builder
                        .build_extract_value(struct_value, index as u32, "asm_output")
                        .map_err(|error| format!("cannot extract assembly output: {error}"))
                })
                .collect::<Result<_, _>>()?
        };
        for (index, operand) in operands.iter().enumerate() {
            if matches!(operand.direction, AssemblyDirection::In) {
                continue;
            }
            if let Some(pointer) = operand.pointer {
                self.builder
                    .build_store(pointer, output_values[index])
                    .map_err(|error| format!("cannot store assembly output: {error}"))?;
            }
        }
        Ok(())
    }

    /// Register-class constraint for an inline-assembly operand (§5.2 allows
    /// any expression; floating-point operands use the target's FP register
    /// class).
    fn asm_operand_constraint(&self, ty: &BasicTypeEnum<'ctx>, target: &str) -> &'static str {
        if !matches!(ty, BasicTypeEnum::FloatType(_)) {
            return "r";
        }
        if target.starts_with("x86_64")
            || target.starts_with("i386")
            || target.starts_with("i486")
            || target.starts_with("i586")
            || target.starts_with("i686")
        {
            "x"
        } else if target.starts_with("aarch64") || target.starts_with("arm") {
            "w"
        } else if target.starts_with("riscv") {
            "f"
        } else {
            "r"
        }
    }

    fn gen_assembly_statement(&mut self, statement: &AssemblyStmt) -> Result<(), String> {
        if statement.clobbers.is_none() {
            let target = self.options.target.as_deref().unwrap_or(crate::HOST_TRIPLE);
            if let (Some(registers), Some(float_registers)) = (
                Self::pinned_asm_registers(target),
                Self::pinned_asm_float_registers(target),
            ) {
                let placeholders = statement
                    .segments
                    .iter()
                    .filter(|segment| matches!(segment, AssemblySegment::Placeholder { .. }))
                    .count();
                if placeholders > 0 && placeholders <= registers.len() + float_registers.len() {
                    return self.gen_pinned_assembly(statement, &registers, &float_registers);
                }
            }
        }
        struct OutputOperand<'ctx> {
            ty: BasicTypeEnum<'ctx>,
            pointer: PointerValue<'ctx>,
            read_write: Option<BasicValueEnum<'ctx>>,
        }
        let mut outputs: Vec<OutputOperand<'ctx>> = Vec::new();
        let mut inputs: Vec<(usize, BasicValueEnum<'ctx>)> = Vec::new();
        let mut mapping: HashMap<usize, usize> = HashMap::new();
        let mut sequence = 0usize;
        for segment in &statement.segments {
            let AssemblySegment::Placeholder {
                expression,
                direction,
            } = segment
            else {
                continue;
            };
            let ty = self
                .sema
                .node_types
                .get(*expression as usize)
                .copied()
                .flatten()
                .ok_or_else(|| "missing assembly operand type".to_string())?;
            let llvm_ty = self.llvm_type(ty)?;
            match direction {
                AssemblyDirection::In => {
                    let value = self.gen_expr(*expression)?;
                    inputs.push((sequence, value));
                }
                AssemblyDirection::Out => {
                    let pointer = self
                        .gen_lvalue(*expression)?
                        .ok_or_else(|| "assembly output is not addressable".to_string())?;
                    mapping.insert(sequence, outputs.len());
                    outputs.push(OutputOperand {
                        ty: llvm_ty,
                        pointer,
                        read_write: None,
                    });
                }
                AssemblyDirection::ReadWrite => {
                    let pointer = self
                        .gen_lvalue(*expression)?
                        .ok_or_else(|| "assembly operand is not addressable".to_string())?;
                    let value = self
                        .builder
                        .build_load(llvm_ty, pointer, "asm_input")
                        .map_err(|error| format!("cannot load assembly operand: {error}"))?;
                    mapping.insert(sequence, outputs.len());
                    outputs.push(OutputOperand {
                        ty: llvm_ty,
                        pointer,
                        read_write: Some(value),
                    });
                }
            }
            sequence += 1;
        }
        // LLVM constraint order: outputs first, then inputs. Read-write operands
        // use an output constraint plus a tied input `"N"`; inputs-only use "r".
        let target = self.options.target.as_deref().unwrap_or(crate::HOST_TRIPLE);
        let mut constraints: Vec<String> = outputs
            .iter()
            .map(|output| format!("={}", self.asm_operand_constraint(&output.ty, target)))
            .collect();
        let mut args: Vec<BasicValueEnum<'ctx>> = Vec::new();
        let mut arg_types: Vec<BasicMetadataTypeEnum<'ctx>> = Vec::new();
        let tied_inputs: Vec<(usize, BasicValueEnum<'ctx>)> = outputs
            .iter()
            .enumerate()
            .filter_map(|(index, output)| output.read_write.map(|value| (index, value)))
            .collect();
        for (index, value) in &tied_inputs {
            constraints.push(index.to_string());
            args.push(*value);
            arg_types.push((*value).get_type().into());
        }
        let input_base = outputs.len() + tied_inputs.len();
        for (offset, (sequence, value)) in inputs.iter().enumerate() {
            mapping.insert(*sequence, input_base + offset);
            constraints.push(
                self.asm_operand_constraint(&value.get_type(), target)
                    .to_string(),
            );
            args.push(*value);
            arg_types.push((*value).get_type().into());
        }
        match statement.clobbers.as_deref() {
            None => {
                // No clobber declaration: assume all registers, flags and memory
                // are clobbered -> a global barrier (§5.2).
                constraints.push("~{memory}".to_string());
                constraints.push("~{cc}".to_string());
                constraints.push("~{flags}".to_string());
                constraints.push("~{fpsr}".to_string());
                constraints.push("~{dirflag}".to_string());
                if outputs.is_empty() && inputs.is_empty() {
                    let target = self.options.target.as_deref().unwrap_or(crate::HOST_TRIPLE);
                    for register in Self::all_register_clobbers(target) {
                        constraints.push(format!("~{{{register}}}"));
                    }
                }
            }
            Some(names) => {
                for name in names {
                    constraints.push(format!("~{{{name}}}"));
                }
            }
        }
        let output_types: Vec<BasicTypeEnum<'ctx>> =
            outputs.iter().map(|output| output.ty).collect();
        let output_type: Option<BasicTypeEnum<'ctx>> = match output_types.len() {
            0 => None,
            1 => Some(output_types[0]),
            _ => Some(self.context.struct_type(&output_types, false).into()),
        };
        let function_type = match output_type {
            Some(ty) => ty.fn_type(&arg_types, false),
            None => self.context.void_type().fn_type(&arg_types, false),
        };
        let mut assembly = String::new();
        let mut placeholder_index = 0usize;
        for segment in &statement.segments {
            match segment {
                AssemblySegment::Text(text) => assembly.push_str(text),
                AssemblySegment::Placeholder { .. } => {
                    assembly.push('$');
                    assembly.push_str(
                        &mapping
                            .get(&placeholder_index)
                            .copied()
                            .ok_or_else(|| "missing assembly operand mapping".to_string())?
                            .to_string(),
                    );
                    placeholder_index += 1;
                }
            }
        }
        let target = self.options.target.as_deref().unwrap_or(crate::HOST_TRIPLE);
        let dialect = if target.starts_with("x86_64")
            || target.starts_with("i386")
            || target.starts_with("i486")
            || target.starts_with("i586")
            || target.starts_with("i686")
        {
            Some(InlineAsmDialect::Intel)
        } else {
            None
        };
        let asm_pointer = self.context.create_inline_asm(
            function_type,
            assembly,
            constraints.join(","),
            true,
            false,
            dialect,
            false,
        );
        let call_args: Vec<BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|value| (*value).into()).collect();
        let call = self
            .builder
            .build_indirect_call(function_type, asm_pointer, &call_args, "asm")
            .map_err(|error| format!("cannot emit inline assembly: {error}"))?;
        let Some(value) = call.try_as_basic_value().basic() else {
            return Ok(());
        };
        if outputs.is_empty() {
            return Ok(());
        }
        let output_values: Vec<BasicValueEnum<'ctx>> = if outputs.len() == 1 {
            vec![value]
        } else {
            let BasicValueEnum::StructValue(struct_value) = value else {
                return Err("inline assembly returned an unexpected value".to_string());
            };
            (0..outputs.len())
                .map(|index| {
                    self.builder
                        .build_extract_value(struct_value, index as u32, "asm_output")
                        .map_err(|error| format!("cannot extract assembly output: {error}"))
                })
                .collect::<Result<_, _>>()?
        };
        for (index, output) in outputs.iter().enumerate() {
            self.builder
                .build_store(output.pointer, output_values[index])
                .map_err(|error| format!("cannot store assembly output: {error}"))?;
        }
        Ok(())
    }

    fn gen_dispose_statement(&mut self, statement: &crate::ast::DisposeStmt) -> Result<(), String> {
        if !matches!(self.ast.node(statement.target).kind, NodeKind::Name(_)) {
            if let Some(local) = self
                .sema
                .dispose_target_units
                .get(&statement.target)
                .copied()
            {
                return self.gen_dispose_local(local);
            }
            return Err("dispose requires a named heap variable".to_string());
        }
        let NodeKind::Name(name) = self.ast.node(statement.target).kind.clone() else {
            return Err("dispose requires a named heap variable".to_string());
        };
        let Some(Resolution::Local(local)) =
            self.sema.resolutions[statement.target as usize].clone()
        else {
            return Err("dispose requires a heap variable".to_string());
        };
        let _ = name;
        self.gen_dispose_local(local)
    }

    /// Emits destructor + deallocation for a local (§5.8).
    fn gen_dispose_local(&mut self, local: u32) -> Result<(), String> {
        let info = self
            .local_info(local)
            .ok_or_else(|| "missing heap information".to_string())?;
        let slot = *self
            .local_slots
            .get(&local)
            .ok_or_else(|| "missing heap slot".to_string())?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        // A reference returned by another function points to a heap unit created
        // there with the default allocator (§5.8/§12.2). Dispose it through the
        // default allocator; the reference was never registered as a local unit.
        if self.sema.dispose_parameter_locals.contains(&local) {
            let instance = self
                .builder
                .build_load(pointer_type, slot, "parameter_heap")
                .map_err(|error| format!("cannot load parameter heap reference: {error}"))?
                .into_pointer_value();
            if let Some(destructor) = self.find_method(info.ty, "Destruct") {
                let function = *self
                    .functions
                    .get(&destructor)
                    .ok_or_else(|| "missing destructor".to_string())?;
                self.builder
                    .build_call(function, &[instance.into()], "destruct")
                    .map_err(|error| format!("cannot call destructor: {error}"))?;
            }
            let instance_struct = self.instance_llvm_type(info.ty)?;
            let allocator_slot = self
                .builder
                .build_struct_gep(instance_struct, instance, 2, "parameter_allocator")
                .map_err(|error| format!("cannot locate allocator header: {error}"))?;
            let header_allocator = self
                .builder
                .build_load(pointer_type, allocator_slot, "parameter_allocator")
                .map_err(|error| format!("cannot load allocator header: {error}"))?
                .into_pointer_value();
            let default_allocator = self.load_default_allocator()?;
            let is_null = self
                .builder
                .build_is_null(header_allocator, "parameter_allocator_null")
                .map_err(|error| format!("cannot test allocator header: {error}"))?;
            let allocator = self
                .builder
                .build_select(
                    is_null,
                    default_allocator,
                    header_allocator,
                    "parameter_allocator",
                )
                .map_err(|error| format!("cannot select allocator: {error}"))?
                .into_pointer_value();
            let (interface_index, method) = self
                .builtin_interface_method("IAllocator", "Deallocate")
                .ok_or_else(|| "IAllocator.Deallocate is missing".to_string())?;
            let arguments = vec![allocator.into(), instance.into()];
            self.gen_interface_call(allocator, interface_index, method, &arguments)?;
            return Ok(());
        }
        if self.sema.heap_custom_reference_locals.contains(&local) {
            let instance = self
                .builder
                .build_load(pointer_type, slot, "custom_heap_reference")
                .map_err(|error| format!("cannot load heap reference: {error}"))?
                .into_pointer_value();
            if let Some(destructor) = self.find_method(info.ty, "Destruct") {
                let function = *self
                    .functions
                    .get(&destructor)
                    .ok_or_else(|| "missing destructor".to_string())?;
                self.builder
                    .build_call(function, &[instance.into()], "destruct")
                    .map_err(|error| format!("cannot call destructor: {error}"))?;
            }
            let instance_struct = self.instance_llvm_type(info.ty)?;
            let allocator_slot = self
                .builder
                .build_struct_gep(instance_struct, instance, 2, "heap_allocator_header")
                .map_err(|error| format!("cannot locate allocator header: {error}"))?;
            let allocator = self
                .builder
                .build_load(pointer_type, allocator_slot, "heap_allocator")
                .map_err(|error| format!("cannot load heap allocator: {error}"))?
                .into_pointer_value();
            let (interface_index, method) = self
                .builtin_interface_method("IAllocator", "Deallocate")
                .ok_or_else(|| "IAllocator.Deallocate is missing".to_string())?;
            let arguments = vec![allocator.into(), instance.into()];
            self.gen_interface_call(allocator, interface_index, method, &arguments)?;
            return Ok(());
        }
        if self.sema.heap_reference_locals.contains(&local) {
            let instance = self
                .builder
                .build_load(pointer_type, slot, "heap_reference")
                .map_err(|error| format!("cannot load heap reference: {error}"))?
                .into_pointer_value();
            if let Some(destructor) = self.find_method(info.ty, "Destruct") {
                let function = *self
                    .functions
                    .get(&destructor)
                    .ok_or_else(|| "missing destructor".to_string())?;
                self.builder
                    .build_call(function, &[instance.into()], "destruct")
                    .map_err(|error| format!("cannot call destructor: {error}"))?;
            }
            let allocator = self.load_default_allocator()?;
            let (interface_index, method) = self
                .builtin_interface_method("IAllocator", "Deallocate")
                .ok_or_else(|| "IAllocator.Deallocate is missing".to_string())?;
            let arguments = vec![allocator.into(), instance.into()];
            self.gen_interface_call(allocator, interface_index, method, &arguments)?;
            return Ok(());
        }
        // Heap storage holds the instance pointer; value storage (scope-lifetime
        // locals, §5.8) is the instance itself.
        let is_heap = info.storage == Storage::Heap;
        if info.storage != Storage::Heap && info.storage != Storage::Value {
            return Err("dispose requires a class or structure variable".to_string());
        }
        let storage = if is_heap {
            self.builder
                .build_load(pointer_type, slot, "heap_pointer")
                .map_err(|error| format!("cannot load heap pointer: {error}"))?
                .into_pointer_value()
        } else {
            slot
        };
        if let Some(destructor) = self.find_method(info.ty, "Destruct") {
            let function = *self
                .functions
                .get(&destructor)
                .ok_or_else(|| "missing destructor".to_string())?;
            self.builder
                .build_call(function, &[storage.into()], "destruct")
                .map_err(|error| format!("cannot call destructor: {error}"))?;
        }
        if is_heap {
            if let Some(allocator_node) = self.sema.heap_allocator_locals.get(&local).copied() {
                let allocator = self.gen_expr(allocator_node)?.into_pointer_value();
                let (interface_index, method) = self
                    .builtin_interface_method("IAllocator", "Deallocate")
                    .ok_or_else(|| "IAllocator.Deallocate is missing".to_string())?;
                let arguments = vec![allocator.into(), storage.into()];
                self.gen_interface_call(allocator, interface_index, method, &arguments)?;
            } else if self.sema.heap_default_allocator_locals.contains(&local) {
                let allocator = self.load_default_allocator()?;
                let (interface_index, method) = self
                    .builtin_interface_method("IAllocator", "Deallocate")
                    .ok_or_else(|| "IAllocator.Deallocate is missing".to_string())?;
                let arguments = vec![allocator.into(), storage.into()];
                self.gen_interface_call(allocator, interface_index, method, &arguments)?;
            } else {
                let free = self
                    .free_fn
                    .ok_or_else(|| "free is not declared".to_string())?;
                self.builder
                    .build_call(free, &[storage.into()], "deallocate")
                    .map_err(|error| format!("cannot deallocate: {error}"))?;
            }
        }
        Ok(())
    }

    fn find_method(&self, ty: TypeId, name: &str) -> Option<u32> {
        let mut current = Some(ty);
        let mut depth = 0;
        while let Some(ty) = current {
            depth += 1;
            if depth > 32 {
                break;
            }
            let Type::Named(index) = self.sema.types.get(ty) else {
                break;
            };
            let definition = &self.sema.type_defs[*index as usize];
            if let Some(list) = definition.methods.get(name) {
                if let Some(first) = list.first() {
                    return Some(*first);
                }
            }
            current = definition.base;
        }
        None
    }

    /// Returns the member access of a method callee, unwrapping a generic
    /// monomorphization (`receiver.Method<...>`) when present.
    fn callee_member_access(&self, callee: NodeId) -> Option<crate::ast::MemberAccess> {
        match self.ast.node(callee).kind.clone() {
            NodeKind::MemberAccess(access) => Some(access),
            NodeKind::Monomorphization(monomorphization) => {
                match self.ast.node(monomorphization.base).kind.clone() {
                    NodeKind::MemberAccess(access) => Some(access),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Generates `node` and applies its implicit conversion operator, if one was
    /// recorded by semantic analysis (§9.7).
    /// Allocates `size` bytes with `malloc`.
    fn malloc_bytes(&mut self, size: u64) -> Result<PointerValue<'ctx>, String> {
        let malloc = self
            .malloc_fn
            .ok_or_else(|| "malloc is not declared".to_string())?;
        let call = self
            .builder
            .build_call(
                malloc,
                &[self.context.i64_type().const_int(size, false).into()],
                "allocate",
            )
            .map_err(|error| format!("cannot allocate memory: {error}"))?;
        match call.try_as_basic_value() {
            ValueKind::Basic(value) => {
                let pointer = value.into_pointer_value();
                if size > 0 {
                    let null = self.context.ptr_type(AddressSpace::default()).const_null();
                    let failed = self
                        .builder
                        .build_int_compare(
                            IntPredicate::EQ,
                            self.builder
                                .build_ptr_to_int(
                                    pointer,
                                    self.context.i64_type(),
                                    "allocation_bits",
                                )
                                .map_err(|error| format!("cannot check allocation: {error}"))?,
                            self.context.i64_type().const_zero(),
                            "allocation_failed",
                        )
                        .map_err(|error| format!("cannot check allocation: {error}"))?;
                    let _ = (null, failed);
                }
                Ok(pointer)
            }
            ValueKind::Instruction(_) => Err("malloc produced no value".to_string()),
        }
    }

    /// Creates the closure object for a function literal (§2.7.9): a static
    /// `{ code, null }` pair when nothing is captured, or a heap-allocated
    /// environment record plus closure when variables are captured.
    fn literal_closure(&mut self, index: u32) -> Result<PointerValue<'ctx>, String> {
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let captures = self.sema.functions[index as usize].captures.clone();
        let code = *self
            .functions
            .get(&index)
            .ok_or_else(|| "missing literal function".to_string())?;
        let code_pointer = code.as_global_value().as_pointer_value();
        if captures.is_empty() {
            if let Some(global) = self.closure_globals.get(&index) {
                return Ok(global.as_pointer_value());
            }
            let closure_type = pointer_type.array_type(2);
            let global =
                self.module
                    .add_global(closure_type, None, &format!("nsc.literal.{index}"));
            let initializer = pointer_type.const_array(&[code_pointer, pointer_type.const_null()]);
            global.set_initializer(&initializer);
            global.set_constant(true);
            self.closure_globals.insert(index, global);
            return Ok(global.as_pointer_value());
        }
        // Environment record.
        let mut offset: u64 = 0;
        let mut alignment: u64 = 1;
        for capture in &captures {
            let (size, align) = self.sema.size_align(capture.ty);
            let align = align.max(1);
            offset = round_up_u64(offset, align);
            alignment = alignment.max(align);
            offset += size;
        }
        let size = round_up_u64(offset, alignment);
        let environment = self.malloc_bytes(size)?;
        for capture in &captures {
            let value = match capture.source {
                CaptureSource::Local(local) => {
                    let slot = *self
                        .local_slots
                        .get(&local)
                        .ok_or_else(|| "missing captured local slot".to_string())?;
                    let storage = self
                        .local_info(local)
                        .map(|info| info.storage)
                        .unwrap_or(Storage::Value);
                    match storage {
                        Storage::Reference => {
                            let pointer = self
                                .builder
                                .build_load(pointer_type, slot, "capture_reference")
                                .map_err(|error| format!("cannot load reference: {error}"))?
                                .into_pointer_value();
                            let llvm_type = self.llvm_type(capture.ty)?;
                            self.builder
                                .build_load(llvm_type, pointer, "captured_value")
                                .map_err(|error| format!("cannot load captured value: {error}"))?
                        }
                        _ => {
                            let llvm_type = self.llvm_type(capture.ty)?;
                            self.builder
                                .build_load(llvm_type, slot, "captured_value")
                                .map_err(|error| format!("cannot load captured value: {error}"))?
                        }
                    }
                }
                CaptureSource::This => {
                    let slot = self
                        .current_this_slot
                        .ok_or_else(|| "captured 'this' outside a method".to_string())?;
                    self.builder
                        .build_load(pointer_type, slot, "captured_this")
                        .map_err(|error| format!("cannot load this: {error}"))?
                }
            };
            let address = self.address_with_size(
                environment,
                1,
                self.context.i64_type().const_int(capture.offset, false),
            )?;
            self.builder
                .build_store(address, value)
                .map_err(|error| format!("cannot store captured value: {error}"))?;
        }
        let closure = self.malloc_bytes(16)?;
        let code_slot = self.address_with_size(closure, 1, self.context.i64_type().const_zero())?;
        let environment_slot = self.address_with_size(
            closure,
            1,
            self.context
                .i64_type()
                .const_int(self.pointer_byte_offset(1), false),
        )?;
        self.builder
            .build_store(code_slot, code_pointer)
            .map_err(|error| format!("cannot store closure code: {error}"))?;
        self.builder
            .build_store(environment_slot, environment)
            .map_err(|error| format!("cannot store closure environment: {error}"))?;
        Ok(closure)
    }

    /// Returns a pointer to the closure object for `index`: a static
    /// `{ code, environment }` pair whose code is a trampoline that prepends the
    /// (unused) environment parameter (§2.7.9).
    fn function_value_closure(&mut self, index: u32) -> Result<PointerValue<'ctx>, String> {
        let key = index;
        if let Some(global) = self.closure_globals.get(&key) {
            return Ok(global.as_pointer_value());
        }
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let info = self.sema.functions[index as usize].parameters.clone();
        let trampoline_name = format!("nsc.valuefn.{index}");
        let trampoline = match self.module.get_function(&trampoline_name) {
            Some(function) => function,
            None => {
                let mut parameter_types: Vec<inkwell::types::BasicMetadataTypeEnum<'ctx>> =
                    Vec::with_capacity(info.len() + 1);
                parameter_types.push(pointer_type.into());
                for parameter in &info {
                    parameter_types.push(self.llvm_parameter_type(parameter)?.into());
                }
                let return_type = self.sema.functions[index as usize].return_type;
                let function_type = match return_type {
                    Some(ty) => self.llvm_type(ty)?.fn_type(&parameter_types, false),
                    None => self.context.void_type().fn_type(&parameter_types, false),
                };
                let function = self
                    .module
                    .add_function(&trampoline_name, function_type, None);
                let entry = self.context.append_basic_block(function, "entry");
                let previous_block = self.builder.get_insert_block();
                let previous_function = self.current_function;
                self.builder.position_at_end(entry);
                let target = *self
                    .functions
                    .get(&index)
                    .ok_or_else(|| "missing function for closure".to_string())?;
                let mut arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                    Vec::with_capacity(info.len());
                for position in 0..info.len() {
                    let value = function
                        .get_nth_param((position + 1) as u32)
                        .ok_or_else(|| "missing trampoline parameter".to_string())?;
                    arguments.push(value.into());
                }
                let call_site = self
                    .builder
                    .build_call(target, &arguments, "closure_call")
                    .map_err(|error| format!("cannot build closure trampoline: {error}"))?;
                match return_type {
                    Some(_) => {
                        let value = match call_site.try_as_basic_value() {
                            ValueKind::Basic(value) => value,
                            ValueKind::Instruction(_) => {
                                return Err("closure trampoline lost its value".to_string())
                            }
                        };
                        self.builder
                            .build_return(Some(&value))
                            .map_err(|error| format!("cannot return: {error}"))?;
                    }
                    None => {
                        self.builder
                            .build_return(None)
                            .map_err(|error| format!("cannot return: {error}"))?;
                    }
                }
                self.current_function = previous_function;
                if let Some(block) = previous_block {
                    self.builder.position_at_end(block);
                }
                function
            }
        };
        let closure_type = pointer_type.array_type(2);
        let global = self
            .module
            .add_global(closure_type, None, &format!("nsc.closure.{index}"));
        let initializer = pointer_type.const_array(&[
            trampoline.as_global_value().as_pointer_value(),
            pointer_type.const_null(),
        ]);
        global.set_initializer(&initializer);
        global.set_constant(true);
        self.closure_globals.insert(key, global);
        Ok(global.as_pointer_value())
    }

    /// Loads the code and environment pointers of a closure value.
    fn load_closure(
        &mut self,
        closure: PointerValue<'ctx>,
    ) -> Result<(PointerValue<'ctx>, PointerValue<'ctx>), String> {
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let code_slot = self.address_with_size(closure, 1, self.context.i64_type().const_zero())?;
        let environment_slot = self.address_with_size(
            closure,
            1,
            self.context
                .i64_type()
                .const_int(self.pointer_byte_offset(1), false),
        )?;
        let code = self
            .builder
            .build_load(pointer_type, code_slot, "closure_code")
            .map_err(|error| format!("cannot load closure code: {error}"))?
            .into_pointer_value();
        let environment = self
            .builder
            .build_load(pointer_type, environment_slot, "closure_env")
            .map_err(|error| format!("cannot load closure environment: {error}"))?
            .into_pointer_value();
        Ok((code, environment))
    }

    fn gen_coerced_expr(&mut self, node: NodeId) -> Result<BasicValueEnum<'ctx>, String> {
        let value = self.gen_expr(node)?;
        match self.sema.implicit_conversions.get(&node).copied() {
            Some(method) => self.gen_operator_call(method, vec![value]),
            None => Ok(value),
        }
    }

    /// Whether a type is or contains a variable-length array (§3.6.1).
    fn type_contains_vla(&self, ty: TypeId) -> bool {
        match self.sema.types.get(ty) {
            crate::sema::types::Type::Vla { .. } => true,
            crate::sema::types::Type::Array { element, .. } => self.type_contains_vla(*element),
            _ => false,
        }
    }

    /// Flattens `array(3) array(n) T` dimension syntax into `[3, n]`.
    fn flat_array_dimensions(&self, node: NodeId) -> Vec<crate::ast::ArrayDimension> {
        let mut dimensions = Vec::new();
        let mut current = node;
        while let NodeKind::ArrayType(array) = self.ast.node(current).kind.clone() {
            dimensions.extend(array.dimensions.iter().cloned());
            current = array.element;
        }
        dimensions
    }

    /// Emits a loop allocating the nested VLA elements of one array/VLA level.
    fn gen_vla_row_loop(
        &mut self,
        base: PointerValue<'ctx>,
        count: IntValue<'ctx>,
        element_size: u64,
        dimensions: &[crate::ast::ArrayDimension],
        dimension_offset: usize,
        element: TypeId,
    ) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let index_slot = self
            .builder
            .build_alloca(self.context.i64_type(), "vla_index")
            .map_err(|error| format!("cannot allocate VLA index: {error}"))?;
        self.builder
            .build_store(index_slot, self.context.i64_type().const_zero())
            .map_err(|error| format!("cannot initialize VLA index: {error}"))?;
        let header = self.context.append_basic_block(function, "vla_header");
        let body = self.context.append_basic_block(function, "vla_body");
        let exit = self.context.append_basic_block(function, "vla_exit");
        self.builder
            .build_unconditional_branch(header)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(header);
        let index = self
            .builder
            .build_load(self.context.i64_type(), index_slot, "vla_index")
            .map_err(|error| format!("cannot load VLA index: {error}"))?
            .into_int_value();
        let condition = self
            .builder
            .build_int_compare(IntPredicate::SLT, index, count, "vla_more")
            .map_err(|error| format!("cannot compare VLA index: {error}"))?;
        self.builder
            .build_conditional_branch(condition, body, exit)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(body);
        let element_address = self.address_with_size(base, element_size, index)?;
        self.gen_vla_storage(element_address, dimensions, dimension_offset, element)?;
        let next = self
            .builder
            .build_int_add(
                index,
                self.context.i64_type().const_int(1, false),
                "vla_next",
            )
            .map_err(|error| format!("cannot increment VLA index: {error}"))?;
        self.builder
            .build_store(index_slot, next)
            .map_err(|error| format!("cannot store VLA index: {error}"))?;
        self.builder
            .build_unconditional_branch(header)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(exit);
        Ok(())
    }

    /// Initialises the nested VLA storage of a value of type `ty` at
    /// `destination` (§3.6.1). Each VLA level stores `{buffer, length}` and
    /// allocates a buffer for its elements; arrays of VLAs initialise every row.
    fn gen_vla_storage(
        &mut self,
        destination: PointerValue<'ctx>,
        dimensions: &[crate::ast::ArrayDimension],
        dimension_offset: usize,
        ty: TypeId,
    ) -> Result<(), String> {
        match self.sema.types.get(ty).clone() {
            crate::sema::types::Type::Vla { element, length } => {
                let length_expression = match dimensions.get(dimension_offset) {
                    Some(crate::ast::ArrayDimension::Size(expression)) => *expression,
                    _ => return Err("VLA type has no size expression".to_string()),
                };
                let length_value = self.gen_expr(length_expression)?;
                let length_i64 = self.as_i64(length_value.into_int_value())?;
                let (element_size, _) = self.sema.size_align(element);
                let bytes = self
                    .builder
                    .build_int_mul(
                        length_i64,
                        self.context.i64_type().const_int(element_size, false),
                        "vla_bytes",
                    )
                    .map_err(|error| format!("cannot compute VLA size: {error}"))?;
                let buffer = self
                    .builder
                    .build_array_alloca(self.context.i8_type(), bytes, "vla_buffer")
                    .map_err(|error| format!("cannot allocate VLA: {error}"))?;
                let struct_type = self.llvm_type(ty)?.into_struct_type();
                let data_field = self
                    .builder
                    .build_struct_gep(struct_type, destination, 0, "vla_data")
                    .map_err(|error| format!("cannot store VLA pointer: {error}"))?;
                self.builder
                    .build_store(data_field, buffer)
                    .map_err(|error| format!("cannot store VLA pointer: {error}"))?;
                let length_field = self
                    .builder
                    .build_struct_gep(struct_type, destination, 1, "vla_length")
                    .map_err(|error| format!("cannot store VLA length: {error}"))?;
                let _ = length;
                self.builder
                    .build_store(length_field, length_value)
                    .map_err(|error| format!("cannot store VLA length: {error}"))?;
                if self.type_contains_vla(element) {
                    self.gen_vla_row_loop(
                        buffer,
                        length_i64,
                        element_size,
                        dimensions,
                        dimension_offset + 1,
                        element,
                    )?;
                }
                Ok(())
            }
            crate::sema::types::Type::Array {
                dimensions: fixed,
                element,
            } => {
                if self.type_contains_vla(element) {
                    let count: u64 = fixed.iter().product();
                    let count = self.context.i64_type().const_int(count, false);
                    let (element_size, _) = self.sema.size_align(element);
                    self.gen_vla_row_loop(
                        destination,
                        count,
                        element_size,
                        dimensions,
                        dimension_offset + fixed.len(),
                        element,
                    )?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Allocates storage for a local whose type is or contains VLAs (§3.6.1).
    fn gen_nested_vla_local(&mut self, type_node: NodeId, local: u32) -> Result<(), String> {
        let slot = *self
            .local_slots
            .get(&local)
            .ok_or_else(|| "missing VLA slot".to_string())?;
        let ty = self.result_local_type(local)?;
        let dimensions = self.flat_array_dimensions(type_node);
        self.gen_vla_storage(slot, &dimensions, 0, ty)
    }

    /// The declared type of a local of the current function.
    fn result_local_type(&self, local: u32) -> Result<TypeId, String> {
        self.local_info(local)
            .map(|info| info.ty)
            .ok_or_else(|| "missing local information".to_string())
    }

    fn gen_local_declaration(&mut self, node: NodeId) -> Result<(), String> {
        let Some(locals) = self.sema.local_declarations.get(&node).cloned() else {
            return Ok(());
        };
        // `local @Name` / `fixed @Name` storage must not be optimised (§14.3.1).
        let verbatim = match self.ast.node(node).kind.clone() {
            NodeKind::Local(declaration) => declaration.items.iter().any(|item| item.verbatim),
            NodeKind::Fixed(declaration) => declaration.modifiers.verbatim,
            _ => false,
        };
        if verbatim {
            self.current_function_verbatim = true;
        }
        let (initializers, type_nodes): (Vec<Option<NodeId>>, Vec<Option<NodeId>>) =
            match self.ast.node(node).kind.clone() {
                NodeKind::Local(declaration) => (
                    declaration.items.iter().map(|item| item.init).collect(),
                    declaration.items.iter().map(|item| item.ty).collect(),
                ),
                NodeKind::Fixed(declaration) => (
                    vec![match declaration.init {
                        Some(Initializer::Expression(expression)) => Some(expression),
                        _ => self.sema.nested_functions.get(&node).copied(),
                    }],
                    vec![declaration.ty],
                ),
                _ => return Ok(()),
            };
        for ((local, initializer), type_node) in locals
            .iter()
            .zip(initializers.iter())
            .zip(type_nodes.iter())
        {
            // Variable-length arrays allocate their buffer at declaration time
            // (§3.6.1).
            if let (Some(type_node), Some(info)) = (type_node, self.local_info(*local)) {
                if self.type_contains_vla(info.ty) {
                    self.gen_nested_vla_local(*type_node, *local)?;
                    continue;
                }
            }
            let Some(initializer) = initializer else {
                continue;
            };
            if matches!(
                self.ast.node(*initializer).kind,
                NodeKind::UninitializedLiteral
            ) {
                continue;
            }
            let value = self.gen_coerced_expr(*initializer)?;
            let slot = *self
                .local_slots
                .get(local)
                .ok_or_else(|| "missing local slot".to_string())?;
            self.builder
                .build_store(slot, value)
                .map_err(|error| format!("cannot initialize local: {error}"))?;
        }
        Ok(())
    }

    fn gen_set_statement(&mut self, statement: &SetStmt) -> Result<(), String> {
        // Free accessor write: call the setter function constant (§3.8.2).
        if let Some(Resolution::FreeAccessor {
            setter,
            local_backing,
            ..
        }) = self.sema.resolutions[statement.target as usize].clone()
        {
            let setter = setter.ok_or_else(|| "accessor is read-only".to_string())?;
            let value = self.gen_expr(statement.value)?;
            let function = *self
                .functions
                .get(&setter)
                .ok_or_else(|| "missing accessor setter".to_string())?;
            let arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                if let Some(local) = local_backing {
                    let slot = *self
                        .local_slots
                        .get(&local)
                        .ok_or_else(|| "missing backing slot".to_string())?;
                    vec![slot.into(), value.into()]
                } else {
                    vec![value.into()]
                };
            self.builder
                .build_call(function, &arguments, "accessor_set")
                .map_err(|error| format!("cannot call accessor setter: {error}"))?;
            return Ok(());
        }
        if let Some(Resolution::Indexer { setter, .. }) =
            self.sema.resolutions[statement.target as usize].clone()
        {
            let setter = setter.ok_or_else(|| "indexer is read-only".to_string())?;
            let NodeKind::Index(index) = self.ast.node(statement.target).kind.clone() else {
                return Err("indexer write requires an index expression".to_string());
            };
            let receiver = self.gen_instance_pointer(index.base)?;
            let index_value = self.gen_expr(index.index)?;
            let value = self.gen_expr(statement.value)?;
            let function = *self
                .functions
                .get(&setter)
                .ok_or_else(|| "missing indexer setter".to_string())?;
            let arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                vec![receiver.into(), index_value.into(), value.into()];
            self.builder
                .build_call(function, &arguments, "indexer_set")
                .map_err(|error| format!("cannot call indexer: {error}"))?;
            return Ok(());
        }
        if let Some(Resolution::Accessor { setter, .. }) =
            self.sema.resolutions[statement.target as usize].clone()
        {
            let setter = setter.ok_or_else(|| "accessor is read-only".to_string())?;
            // Static accessors take only the value parameter (§9.15).
            if self.sema.functions[setter as usize].parameters.len() == 1 {
                let function = *self
                    .functions
                    .get(&setter)
                    .ok_or_else(|| "missing static accessor setter".to_string())?;
                let value = self.gen_expr(statement.value)?;
                self.builder
                    .build_call(function, &[value.into()], "static_accessor_set")
                    .map_err(|error| format!("cannot call accessor setter: {error}"))?;
                return Ok(());
            }
            let NodeKind::MemberAccess(access) = self.ast.node(statement.target).kind.clone()
            else {
                return Err("accessor write requires a member access".to_string());
            };
            let receiver = self.gen_instance_pointer(access.base)?;
            let receiver_type = self.type_of(access.base);
            let value = self.gen_expr(statement.value)?;
            self.gen_method_dispatch(setter, receiver_type, receiver, vec![value.into()])?;
            return Ok(());
        }
        let pointer = self
            .gen_lvalue(statement.target)?
            .ok_or_else(|| "assignment target is not addressable".to_string())?;
        let value = self.gen_coerced_expr(statement.value)?;
        self.builder
            .build_store(pointer, value)
            .map_err(|error| format!("cannot assign: {error}"))?;
        Ok(())
    }

    fn gen_compound_set_statement(
        &mut self,
        node: NodeId,
        statement: &crate::ast::CompoundSetStmt,
    ) -> Result<(), String> {
        if let Some(Resolution::Accessor { getter, setter }) =
            self.sema.resolutions[statement.target as usize].clone()
        {
            let getter = getter.ok_or_else(|| "accessor is write-only".to_string())?;
            let setter = setter.ok_or_else(|| "accessor is read-only".to_string())?;
            let NodeKind::MemberAccess(access) = self.ast.node(statement.target).kind.clone()
            else {
                return Err("accessor write requires a member access".to_string());
            };
            let receiver = self.gen_instance_pointer(access.base)?;
            let receiver_type = self.type_of(access.base);
            // The RHS is evaluated before the current value is read (§5.7).
            let value = self.gen_coerced_expr(statement.value)?;
            let current_call =
                self.gen_method_dispatch(getter, receiver_type, receiver, Vec::new())?;
            let current = match current_call.try_as_basic_value() {
                ValueKind::Basic(value) => value,
                ValueKind::Instruction(_) => {
                    return Err("accessor getter produced no value".to_string());
                }
            };
            let target_type = self.type_of(statement.target);
            if let Some(method) = self.sema.compound_operators.get(&node).copied() {
                if self.sema.functions[method as usize]
                    .parameters
                    .iter()
                    .any(|parameter| parameter.by_ref)
                {
                    return Err(
                        "a by-reference operator cannot implement an accessor compound assignment"
                            .to_string(),
                    );
                }
            }
            let result = if let Some(method) = self.sema.compound_operators.get(&node).copied() {
                self.gen_operator_call(method, vec![current, value])?
            } else {
                self.build_arithmetic(statement.op, current, value, target_type, statement.target)?
            };
            self.gen_method_dispatch(setter, receiver_type, receiver, vec![result.into()])?;
            return Ok(());
        }
        let pointer = self
            .gen_lvalue(statement.target)?
            .ok_or_else(|| "assignment target is not addressable".to_string())?;
        let target_type = self.type_of(statement.target);
        let llvm_type = self.llvm_type(target_type)?;
        if let Some(method) = self.sema.compound_operators.get(&node).copied() {
            if self.sema.functions[method as usize]
                .parameters
                .iter()
                .any(|parameter| parameter.by_ref)
            {
                let result =
                    self.gen_operator_call_nodes(method, &[statement.target, statement.value])?;
                self.builder
                    .build_store(pointer, result)
                    .map_err(|error| format!("cannot assign: {error}"))?;
                return Ok(());
            }
        }
        // The RHS is evaluated before the current value is read (§5.7).
        let value = self.gen_coerced_expr(statement.value)?;
        let current = self
            .builder
            .build_load(llvm_type, pointer, "compound_current")
            .map_err(|error| format!("cannot load target: {error}"))?;
        if let Some(method) = self.sema.compound_operators.get(&node).copied() {
            let result = self.gen_operator_call(method, vec![current, value])?;
            self.builder
                .build_store(pointer, result)
                .map_err(|error| format!("cannot assign: {error}"))?;
            return Ok(());
        }
        // Pointer compound arithmetic (§3.6.2): `p += i` / `p -= i`.
        let result = if matches!(self.sema.types.get(target_type), Type::Pointer { .. })
            && matches!(statement.op, BinaryOp::Add | BinaryOp::Subtract)
        {
            let base = current.into_pointer_value();
            let offset = self.pointer_offset(value.into_int_value())?;
            let offset = if statement.op == BinaryOp::Subtract {
                self.builder
                    .build_int_neg(offset, "negate_offset")
                    .map_err(|error| format!("cannot negate offset: {error}"))?
            } else {
                offset
            };
            let unit = match self.sema.types.get(target_type) {
                Type::Pointer {
                    target: Some(target),
                } => self.sema.size_align(*target).0.max(1),
                _ => 1,
            };
            self.address_with_size(base, unit, offset)?.into()
        } else {
            match statement.op {
                BinaryOp::Add
                | BinaryOp::Subtract
                | BinaryOp::Multiply
                | BinaryOp::Divide
                | BinaryOp::Remainder
                | BinaryOp::BitwiseAnd
                | BinaryOp::BitwiseOr
                | BinaryOp::BitwiseXor
                | BinaryOp::ShiftLeft
                | BinaryOp::ShiftRight
                | BinaryOp::CircularShiftLeft
                | BinaryOp::CircularShiftRight => self.build_arithmetic(
                    statement.op,
                    current,
                    value,
                    target_type,
                    statement.target,
                )?,
                _ => return Err("unsupported compound assignment operator".to_string()),
            }
        };
        self.builder
            .build_store(pointer, result)
            .map_err(|error| format!("cannot assign: {error}"))?;
        Ok(())
    }

    fn gen_if_statement(&mut self, statement: &crate::ast::IfStmt) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let end_block = self.context.append_basic_block(function, "if_end");
        for (index, branch) in statement.branches.iter().enumerate() {
            let condition = self.gen_expr(branch.condition)?.into_int_value();
            let condition = self.as_boolean_i1(condition);
            let then_block = self.context.append_basic_block(function, "if_then");
            let else_block =
                if index + 1 == statement.branches.len() && statement.else_block.is_none() {
                    end_block
                } else {
                    self.context.append_basic_block(function, "if_else")
                };
            self.builder
                .build_conditional_branch(condition, then_block, else_block)
                .map_err(|error| format!("cannot branch: {error}"))?;
            self.builder.position_at_end(then_block);
            self.gen_block_contents(branch.body)?;
            if self
                .builder
                .get_insert_block()
                .is_some_and(|block| block.get_terminator().is_none())
            {
                self.builder
                    .build_unconditional_branch(end_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
            self.builder.position_at_end(else_block);
        }
        if let Some(else_block) = statement.else_block {
            self.gen_block_contents(else_block)?;
            if self
                .builder
                .get_insert_block()
                .is_some_and(|block| block.get_terminator().is_none())
            {
                self.builder
                    .build_unconditional_branch(end_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
        }
        self.builder.position_at_end(end_block);
        Ok(())
    }

    fn gen_while_loop(&mut self, statement: &crate::ast::LoopStmt) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let condition_block = self.context.append_basic_block(function, "while_condition");
        let body_block = self.context.append_basic_block(function, "while_body");
        let end_block = self.context.append_basic_block(function, "while_end");
        self.builder
            .build_unconditional_branch(condition_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(condition_block);
        let condition = self.gen_expr(statement.condition)?.into_int_value();
        let condition = self.as_boolean_i1(condition);
        self.builder
            .build_conditional_branch(condition, body_block, end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(body_block);
        self.loops.push(LoopInfo {
            label: statement.label.clone(),
            break_block: end_block,
            continue_block: condition_block,
        });
        self.gen_block_contents(statement.body)?;
        self.loops.pop();
        if self
            .builder
            .get_insert_block()
            .is_some_and(|block| block.get_terminator().is_none())
        {
            self.builder
                .build_unconditional_branch(condition_block)
                .map_err(|error| format!("cannot branch: {error}"))?;
        }
        self.builder.position_at_end(end_block);
        Ok(())
    }

    fn gen_do_while(
        &mut self,
        label: &Option<String>,
        body: NodeId,
        condition: NodeId,
    ) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let body_block = self.context.append_basic_block(function, "do_body");
        let condition_block = self.context.append_basic_block(function, "do_condition");
        let end_block = self.context.append_basic_block(function, "do_end");
        self.builder
            .build_unconditional_branch(body_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(body_block);
        self.loops.push(LoopInfo {
            label: label.clone(),
            break_block: end_block,
            continue_block: condition_block,
        });
        self.gen_block_contents(body)?;
        self.loops.pop();
        if self
            .builder
            .get_insert_block()
            .is_some_and(|block| block.get_terminator().is_none())
        {
            self.builder
                .build_unconditional_branch(condition_block)
                .map_err(|error| format!("cannot branch: {error}"))?;
        }
        self.builder.position_at_end(condition_block);
        let value = self.gen_expr(condition)?.into_int_value();
        let value = self.as_boolean_i1(value);
        self.builder
            .build_conditional_branch(value, body_block, end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end_block);
        Ok(())
    }

    /// Lowers `for` over an `IIterator`/`IIterable` target (§5.6): repeatedly
    /// call `Next()`, bind the `Value` payload, and leave on `Null`.
    fn gen_for_iterator(
        &mut self,
        node: NodeId,
        statement: &ForStmt,
        info: ForIteratorInfo,
    ) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let binding_local = *self
            .sema
            .loop_bindings
            .get(&node)
            .ok_or_else(|| "missing for binding".to_string())?;
        let binding_slot = *self
            .local_slots
            .get(&binding_local)
            .ok_or_else(|| "missing for binding slot".to_string())?;
        let binding_type = self.type_of(node);
        let Type::Named(iterator_index) = self.sema.types.get(info.iterator_interface).clone()
        else {
            return Err("iterator interface is not a named type".to_string());
        };
        let next_method = *self.sema.type_defs[iterator_index as usize]
            .methods
            .get("Next")
            .and_then(|methods| methods.first())
            .ok_or_else(|| "IIterator.Next is missing".to_string())?;
        let target_value = self.gen_expr(info.target)?;
        let iterator = if info.use_accessor {
            let iterable_interface = info
                .iterable_interface
                .ok_or_else(|| "missing iterable interface".to_string())?;
            let Type::Named(iterable_index) = self.sema.types.get(iterable_interface).clone()
            else {
                return Err("iterable interface is not a named type".to_string());
            };
            let getter = self.sema.type_defs[iterable_index as usize]
                .accessors
                .iter()
                .find(|accessor| accessor.name == "Iterator")
                .and_then(|accessor| accessor.getter)
                .ok_or_else(|| "IIterable.Iterator getter is missing".to_string())?;
            let receiver = target_value.into_pointer_value();
            let call =
                self.gen_interface_call(receiver, iterable_index, getter, &[receiver.into()])?;
            match call.try_as_basic_value() {
                ValueKind::Basic(value) => value.into_pointer_value(),
                ValueKind::Instruction(_) => {
                    return Err("Iterator accessor produced no value".to_string())
                }
            }
        } else {
            target_value.into_pointer_value()
        };
        let optional_type = self.sema.functions[next_method as usize]
            .return_type
            .ok_or_else(|| "IIterator.Next must return Optional".to_string())?;
        let optional_llvm = self.instance_llvm_type(optional_type)?;
        let Type::Named(optional_index) = self.sema.types.get(optional_type).clone() else {
            return Err("IIterator.Next must return a variant".to_string());
        };
        let payload_offset = self.sema.type_defs[optional_index as usize].payload_offset;
        let value_state = self.sema.type_defs[optional_index as usize]
            .variant_states
            .iter()
            .position(|state| state.name == "Value")
            .unwrap_or(0) as u64;
        let condition_block = self
            .context
            .append_basic_block(function, "for_iterator_next");
        let body_block = self
            .context
            .append_basic_block(function, "for_iterator_body");
        let end_block = self
            .context
            .append_basic_block(function, "for_iterator_end");
        self.builder
            .build_unconditional_branch(condition_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(condition_block);
        let call =
            self.gen_interface_call(iterator, iterator_index, next_method, &[iterator.into()])?;
        let value = match call.try_as_basic_value() {
            ValueKind::Basic(value) => value,
            ValueKind::Instruction(_) => return Err("IIterator.Next produced no value".to_string()),
        };
        let slot = self
            .builder
            .build_alloca(optional_llvm, "iterator_value")
            .map_err(|error| format!("cannot allocate iterator value: {error}"))?;
        self.builder
            .build_store(slot, value)
            .map_err(|error| format!("cannot store iterator value: {error}"))?;
        let tag = self
            .builder
            .build_load(self.context.i8_type(), slot, "iterator_tag")
            .map_err(|error| format!("cannot load iterator tag: {error}"))?
            .into_int_value();
        let is_value = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                tag,
                self.context.i8_type().const_int(value_state, false),
                "iterator_has_value",
            )
            .map_err(|error| format!("cannot compare iterator tag: {error}"))?;
        self.builder
            .build_conditional_branch(is_value, body_block, end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(body_block);
        let element_type = self.llvm_type(info.element)?;
        let element = self
            .builder
            .build_load(
                element_type,
                self.address_with_size(
                    slot,
                    1,
                    self.context.i64_type().const_int(payload_offset, false),
                )?,
                "iterator_payload",
            )
            .map_err(|error| format!("cannot load iterator payload: {error}"))?;
        let element = if info.element == binding_type {
            element
        } else {
            self.convert(element, info.element, binding_type)?
        };
        self.builder
            .build_store(binding_slot, element)
            .map_err(|error| format!("cannot store loop variable: {error}"))?;
        self.loops.push(LoopInfo {
            label: statement.label.clone(),
            break_block: end_block,
            continue_block: condition_block,
        });
        self.gen_statement(statement.body)?;
        self.loops.pop();
        if self
            .builder
            .get_insert_block()
            .is_some_and(|block| block.get_terminator().is_none())
        {
            self.builder
                .build_unconditional_branch(condition_block)
                .map_err(|error| format!("cannot branch: {error}"))?;
        }
        self.builder.position_at_end(end_block);
        Ok(())
    }

    fn gen_for_statement(&mut self, node: NodeId, statement: &ForStmt) -> Result<(), String> {
        if let Some(info) = self.sema.for_iterators.get(&node).copied() {
            return self.gen_for_iterator(node, statement, info);
        }
        let function = self.current_llvm_function()?;
        let binding_type = self.type_of(node);
        let llvm_type = self.llvm_type(binding_type)?;
        // An omitted iteration variable still needs a private counter slot, but
        // the body cannot refer to it (§5.9.5).
        let binding_slot = match self.sema.loop_bindings.get(&node) {
            Some(binding_local) => *self
                .local_slots
                .get(binding_local)
                .ok_or_else(|| "missing for binding slot".to_string())?,
            None => self
                .builder
                .build_alloca(llvm_type, "for_counter")
                .map_err(|error| format!("cannot allocate loop counter: {error}"))?,
        };
        let condition_block = self.context.append_basic_block(function, "for_condition");
        let body_block = self.context.append_basic_block(function, "for_body");
        let increment_block = self.context.append_basic_block(function, "for_increment");
        let end_block = self.context.append_basic_block(function, "for_end");

        match &statement.target {
            ForTarget::Range(range) => {
                let start = self.gen_expr(range.start)?;
                self.builder
                    .build_store(binding_slot, start)
                    .map_err(|error| format!("cannot initialize loop variable: {error}"))?;
                let end_value = self.gen_expr(range.end)?.into_int_value();
                let step_value = match range.step {
                    Some(step) => self.gen_expr(step)?.into_int_value(),
                    None if range.direction == crate::ast::RangeDirection::Ascending => {
                        llvm_type.into_int_type().const_int(1, false)
                    }
                    None if range.direction == crate::ast::RangeDirection::Descending => {
                        llvm_type.into_int_type().const_int(u64::MAX, true)
                    }
                    None => {
                        // Auto direction: +1 when start <= end, -1 otherwise.
                        let current = self
                            .builder
                            .build_load(llvm_type, binding_slot, "current")
                            .map_err(|error| format!("cannot load loop variable: {error}"))?
                            .into_int_value();
                        let predicate = if self.is_signed(binding_type) {
                            IntPredicate::SLT
                        } else {
                            IntPredicate::ULT
                        };
                        let ascending = self
                            .builder
                            .build_int_compare(predicate, current, end_value, "ascending")
                            .map_err(|error| format!("cannot compare: {error}"))?;
                        let one = llvm_type.into_int_type().const_int(1, false);
                        let minus_one = llvm_type.into_int_type().const_int(u64::MAX, true);
                        self.builder
                            .build_select(ascending, one, minus_one, "default_step")
                            .map_err(|error| format!("cannot select step: {error}"))?
                            .into_int_value()
                    }
                };
                self.builder
                    .build_unconditional_branch(condition_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;

                self.builder.position_at_end(condition_block);
                let current = self
                    .builder
                    .build_load(llvm_type, binding_slot, "current")
                    .map_err(|error| format!("cannot load loop variable: {error}"))?
                    .into_int_value();
                let signed = self.is_signed(binding_type);
                // Test `current <= end` for ascending steps and `current >= end`
                // otherwise; both selected with the sign of the step.
                let positive = self
                    .builder
                    .build_int_compare(
                        if signed {
                            IntPredicate::SGT
                        } else {
                            IntPredicate::UGT
                        },
                        step_value,
                        llvm_type.into_int_type().const_zero(),
                        "step_positive",
                    )
                    .map_err(|error| format!("cannot compare: {error}"))?;
                let ascending_test = self
                    .builder
                    .build_int_compare(
                        if range.inclusive {
                            if signed {
                                IntPredicate::SLE
                            } else {
                                IntPredicate::ULE
                            }
                        } else if signed {
                            IntPredicate::SLT
                        } else {
                            IntPredicate::ULT
                        },
                        current,
                        end_value,
                        "ascending_test",
                    )
                    .map_err(|error| format!("cannot compare: {error}"))?;
                let descending_test = self
                    .builder
                    .build_int_compare(
                        if range.inclusive {
                            if signed {
                                IntPredicate::SGE
                            } else {
                                IntPredicate::UGE
                            }
                        } else if signed {
                            IntPredicate::SGT
                        } else {
                            IntPredicate::UGT
                        },
                        current,
                        end_value,
                        "descending_test",
                    )
                    .map_err(|error| format!("cannot compare: {error}"))?;
                let condition = match range.direction {
                    crate::ast::RangeDirection::Ascending => ascending_test,
                    crate::ast::RangeDirection::Descending => descending_test,
                    crate::ast::RangeDirection::Auto => self
                        .builder
                        .build_select(positive, ascending_test, descending_test, "for_condition")
                        .map_err(|error| format!("cannot select condition: {error}"))?
                        .into_int_value(),
                };
                let condition = self.as_boolean_i1(condition);
                self.builder
                    .build_conditional_branch(condition, body_block, end_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;

                self.builder.position_at_end(body_block);
                self.loops.push(LoopInfo {
                    label: statement.label.clone(),
                    break_block: end_block,
                    continue_block: increment_block,
                });
                self.gen_block_contents(statement.body)?;
                self.loops.pop();
                if self
                    .builder
                    .get_insert_block()
                    .is_some_and(|block| block.get_terminator().is_none())
                {
                    self.builder
                        .build_unconditional_branch(increment_block)
                        .map_err(|error| format!("cannot branch: {error}"))?;
                }
                self.builder.position_at_end(increment_block);
                let current = self
                    .builder
                    .build_load(llvm_type, binding_slot, "current")
                    .map_err(|error| format!("cannot load loop variable: {error}"))?
                    .into_int_value();
                let next = self
                    .builder
                    .build_int_add(current, step_value, "next")
                    .map_err(|error| format!("cannot increment: {error}"))?;
                self.builder
                    .build_store(binding_slot, next)
                    .map_err(|error| format!("cannot store loop variable: {error}"))?;
                self.builder
                    .build_unconditional_branch(condition_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
                self.builder.position_at_end(end_block);
            }
            ForTarget::Expression(target) => {
                let target_type = self.type_of(*target);
                let is_fixed_array = matches!(self.sema.types.get(target_type), Type::Array { .. });
                let array_llvm = self.llvm_type(target_type)?;
                let element_llvm = self.llvm_type(binding_type)?;
                let base_pointer = match self.gen_lvalue(*target)? {
                    Some(pointer) => pointer,
                    None => {
                        let value = self.gen_expr(*target)?;
                        let slot = self
                            .builder
                            .build_alloca(array_llvm, "for_array")
                            .map_err(|error| format!("cannot allocate array: {error}"))?;
                        self.builder
                            .build_store(slot, value)
                            .map_err(|error| format!("cannot store array: {error}"))?;
                        slot
                    }
                };
                // Fixed arrays have a constant length; variable-length arrays
                // carry `{pointer, length}` (§3.6.1).
                let vla = match self.sema.types.get(target_type).clone() {
                    Type::Array { dimensions, .. } => Some((
                        base_pointer,
                        self.context.i64_type().const_int(dimensions[0], false),
                    )),
                    Type::Vla { length, .. } => {
                        let struct_type = array_llvm.into_struct_type();
                        let data_field = self
                            .builder
                            .build_struct_gep(struct_type, base_pointer, 0, "for_vla_data")
                            .map_err(|error| format!("cannot load VLA data: {error}"))?;
                        let pointer_type = self.context.ptr_type(AddressSpace::default());
                        let data = self
                            .builder
                            .build_load(pointer_type, data_field, "for_vla_buffer")
                            .map_err(|error| format!("cannot load VLA buffer: {error}"))?
                            .into_pointer_value();
                        let length_field = self
                            .builder
                            .build_struct_gep(struct_type, base_pointer, 1, "for_vla_length")
                            .map_err(|error| format!("cannot load VLA length: {error}"))?;
                        let length_llvm = self.llvm_type(length)?;
                        let length_value = self
                            .builder
                            .build_load(length_llvm, length_field, "for_vla_len")
                            .map_err(|error| format!("cannot load VLA length: {error}"))?
                            .into_int_value();
                        let length_i64 = self.as_i64(length_value)?;
                        Some((data, length_i64))
                    }
                    _ => None,
                };
                let Some((pointer, length)) = vla else {
                    return Err("for iteration requires an array".to_string());
                };
                let _ = is_fixed_array;
                let index_slot = self
                    .builder
                    .build_alloca(self.context.i64_type(), "for_index")
                    .map_err(|error| format!("cannot allocate index: {error}"))?;
                self.builder
                    .build_store(index_slot, self.context.i64_type().const_zero())
                    .map_err(|error| format!("cannot store index: {error}"))?;
                self.builder
                    .build_unconditional_branch(condition_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;

                self.builder.position_at_end(condition_block);
                let index = self
                    .builder
                    .build_load(self.context.i64_type(), index_slot, "index")
                    .map_err(|error| format!("cannot load index: {error}"))?
                    .into_int_value();
                let condition = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, index, length, "for_test")
                    .map_err(|error| format!("cannot compare: {error}"))?;
                self.builder
                    .build_conditional_branch(condition, body_block, end_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;

                self.builder.position_at_end(body_block);
                let index = self
                    .builder
                    .build_load(self.context.i64_type(), index_slot, "index")
                    .map_err(|error| format!("cannot load index: {error}"))?
                    .into_int_value();
                let element_pointer = self.element_address(pointer, binding_type, index)?;
                if statement.by_ref {
                    // The binding aliases the element, so assignments inside the
                    // body write the array (§5.9.5).
                    self.builder
                        .build_store(binding_slot, element_pointer)
                        .map_err(|error| format!("cannot store element reference: {error}"))?;
                } else {
                    let value = self
                        .builder
                        .build_load(element_llvm, element_pointer, "element")
                        .map_err(|error| format!("cannot load element: {error}"))?;
                    self.builder
                        .build_store(binding_slot, value)
                        .map_err(|error| format!("cannot store element: {error}"))?;
                }
                self.loops.push(LoopInfo {
                    label: statement.label.clone(),
                    break_block: end_block,
                    continue_block: increment_block,
                });
                self.gen_block_contents(statement.body)?;
                self.loops.pop();
                if self
                    .builder
                    .get_insert_block()
                    .is_some_and(|block| block.get_terminator().is_none())
                {
                    self.builder
                        .build_unconditional_branch(increment_block)
                        .map_err(|error| format!("cannot branch: {error}"))?;
                }
                self.builder.position_at_end(increment_block);
                let index = self
                    .builder
                    .build_load(self.context.i64_type(), index_slot, "index")
                    .map_err(|error| format!("cannot load index: {error}"))?
                    .into_int_value();
                let next = self
                    .builder
                    .build_int_add(index, self.context.i64_type().const_int(1, false), "next")
                    .map_err(|error| format!("cannot increment: {error}"))?;
                self.builder
                    .build_store(index_slot, next)
                    .map_err(|error| format!("cannot store index: {error}"))?;
                self.builder
                    .build_unconditional_branch(condition_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
                self.builder.position_at_end(end_block);
            }
        }
        Ok(())
    }

    fn find_loop(&self, label: Option<&str>) -> Result<&LoopInfo<'ctx>, String> {
        match label {
            None => self
                .loops
                .last()
                .ok_or_else(|| "break/continue outside of a loop".to_string()),
            Some(label) => self
                .loops
                .iter()
                .rev()
                .find(|info| info.label.as_deref() == Some(label))
                .ok_or_else(|| format!("unknown loop label '{label}'")),
        }
    }

    /// Lowers an argument matched by a function's trailing `wildcard` (§3.6.3).
    ///
    /// The specification forbids validating these arguments, so only the ABI
    /// promotions needed by the platform default convention are applied:
    /// small integers and booleans are promoted to `i32`, `float(4)` to `f64`,
    /// and arrays/VLAs decay to a pointer to their elements.
    #[allow(unsafe_code)]
    fn gen_variadic_argument(&mut self, node: NodeId) -> Result<BasicValueEnum<'ctx>, String> {
        let value = self.gen_coerced_expr(node)?;
        let ty = self.type_of(node);
        match self.sema.types.get(ty).clone() {
            Type::Integer { bytes, signed } if bytes < 4 => {
                let cast = self
                    .builder
                    .build_int_cast_sign_flag(
                        value.into_int_value(),
                        self.context.i32_type(),
                        signed,
                        "vararg_int",
                    )
                    .map_err(|error| format!("cannot promote variadic argument: {error}"))?;
                Ok(cast.into())
            }
            Type::Boolean => {
                let cast = self
                    .builder
                    .build_int_cast_sign_flag(
                        value.into_int_value(),
                        self.context.i32_type(),
                        false,
                        "vararg_bool",
                    )
                    .map_err(|error| format!("cannot promote variadic argument: {error}"))?;
                Ok(cast.into())
            }
            Type::Float { bytes: 4 } => {
                let cast = self
                    .builder
                    .build_float_ext(
                        value.into_float_value(),
                        self.context.f64_type(),
                        "vararg_float",
                    )
                    .map_err(|error| format!("cannot promote variadic argument: {error}"))?;
                Ok(cast.into())
            }
            Type::Array { .. } => {
                let llvm_type = self.llvm_type(ty)?;
                let slot = self
                    .builder
                    .build_alloca(llvm_type, "vararg_array")
                    .map_err(|error| format!("cannot spill variadic array: {error}"))?;
                self.builder
                    .build_store(slot, value)
                    .map_err(|error| format!("cannot store variadic array: {error}"))?;
                let zero = self.context.i32_type().const_zero();
                let pointer = unsafe {
                    self.builder
                        .build_gep(llvm_type, slot, &[zero, zero], "vararg_data")
                }
                .map_err(|error| format!("cannot decay variadic array: {error}"))?;
                Ok(pointer.into())
            }
            Type::Vla { .. } => {
                let llvm_type = self.llvm_type(ty)?;
                let slot = self
                    .builder
                    .build_alloca(llvm_type, "vararg_vla")
                    .map_err(|error| format!("cannot spill variadic VLA: {error}"))?;
                self.builder
                    .build_store(slot, value)
                    .map_err(|error| format!("cannot store variadic VLA: {error}"))?;
                let struct_type = llvm_type.into_struct_type();
                let data = self
                    .builder
                    .build_struct_gep(struct_type, slot, 0, "vararg_data")
                    .map_err(|error| format!("cannot load variadic VLA data: {error}"))?;
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let data = self
                    .builder
                    .build_load(pointer_type, data, "vararg_buffer")
                    .map_err(|error| format!("cannot load variadic VLA data: {error}"))?;
                Ok(data)
            }
            _ => Ok(value),
        }
    }

    fn gen_return_statement(
        &mut self,
        node: NodeId,
        statement: &crate::ast::ReturnStmt,
    ) -> Result<(), String> {
        let disposals = self
            .sema
            .jump_dispose
            .get(&node)
            .cloned()
            .unwrap_or_default();
        match statement.value {
            Some(value) => {
                // The returned expression is evaluated before the end-of-lifetime
                // disposal, since it may read heap units that are about to be
                // released (§12.2). If there is nothing to dispose the constant
                // is returned directly so folded IR stays foldable.
                let value = self.gen_coerced_expr(value)?;
                if disposals.is_empty() {
                    self.builder
                        .build_return(Some(&value))
                        .map_err(|error| format!("cannot return: {error}"))?;
                    return Ok(());
                }
                let llvm_type = value.get_type();
                let slot = self
                    .builder
                    .build_alloca(llvm_type, "returned_value")
                    .map_err(|error| format!("cannot allocate returned value: {error}"))?;
                self.builder
                    .build_store(slot, value)
                    .map_err(|error| format!("cannot store returned value: {error}"))?;
                for local in disposals {
                    self.gen_dispose_local(local)?;
                }
                let value = self
                    .builder
                    .build_load(llvm_type, slot, "returned")
                    .map_err(|error| format!("cannot load returned value: {error}"))?;
                self.builder
                    .build_return(Some(&value))
                    .map_err(|error| format!("cannot return: {error}"))?;
                Ok(())
            }
            None => {
                for local in disposals {
                    self.gen_dispose_local(local)?;
                }
                self.builder
                    .build_return(None)
                    .map_err(|error| format!("cannot return: {error}"))?;
                Ok(())
            }
        }
    }

    fn gen_match_statement(&mut self, node: NodeId, statement: &MatchStmt) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let end_block = self.context.append_basic_block(function, "match_end");
        let value_type = self.type_of(statement.value);
        let value = self.gen_expr(statement.value)?;
        let llvm_type = self.llvm_type(value_type)?;
        let value_slot = self
            .builder
            .build_alloca(llvm_type, "match_value")
            .map_err(|error| format!("cannot allocate match value: {error}"))?;
        self.builder
            .build_store(value_slot, value)
            .map_err(|error| format!("cannot store match value: {error}"))?;

        for (case_index, case) in statement.cases.iter().enumerate() {
            let case_block = self.context.append_basic_block(function, "match_case");
            let next_block = self.context.append_basic_block(function, "match_next");
            let pattern_info = self
                .sema
                .match_patterns
                .get(&(node, case_index as u32))
                .cloned();
            let (condition, binding): (IntValue<'ctx>, Option<MatchPatternInfo>) =
                match pattern_info.clone() {
                    Some(MatchPatternInfo::IsVariant { type_id, state, .. }) => {
                        let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                            return Err("variant pattern requires a variant".to_string());
                        };
                        let tag_type = self.sema.type_defs[index as usize]
                            .tag_type
                            .ok_or_else(|| "variant has no tag type".to_string())?;
                        let tag_llvm = self.llvm_type(tag_type)?.into_int_type();
                        let tag_address = self.address_with_size(
                            value_slot,
                            1,
                            self.context.i64_type().const_zero(),
                        )?;
                        let tag = self
                            .builder
                            .build_load(tag_llvm, tag_address, "variant_tag")
                            .map_err(|error| format!("cannot load variant tag: {error}"))?
                            .into_int_value();
                        let condition = self
                            .builder
                            .build_int_compare(
                                IntPredicate::EQ,
                                tag,
                                tag_llvm.const_int(u64::from(state), false),
                                "is_state",
                            )
                            .map_err(|error| format!("cannot compare state: {error}"))?;
                        (condition, pattern_info)
                    }
                    Some(MatchPatternInfo::Operator { method })
                    | Some(MatchPatternInfo::DerivedNotEqual { method }) => {
                        let expression =
                            match &case.pattern {
                                Some(Pattern::Equal(expression)) => *expression,
                                Some(Pattern::Comparison { value, .. }) => *value,
                                _ => return Err(
                                    "operator pattern requires an equality or comparison pattern"
                                        .to_string(),
                                ),
                            };
                        let value = self
                            .builder
                            .build_load(llvm_type, value_slot, "match_load")
                            .map_err(|error| format!("cannot load match value: {error}"))?;
                        let pattern = self.gen_expr(expression)?;
                        let result = self.gen_operator_call(method, vec![value, pattern])?;
                        let negated =
                            matches!(pattern_info, Some(MatchPatternInfo::DerivedNotEqual { .. }));
                        let result = if negated {
                            self.negate_boolean(result)?
                        } else {
                            result
                        };
                        (result.into_int_value(), None)
                    }
                    Some(MatchPatternInfo::DerivedComparison { ordering, equality }) => {
                        let expression = match &case.pattern {
                            Some(Pattern::Comparison { value, .. }) => *value,
                            _ => {
                                return Err(
                                    "derived comparison pattern requires a comparison pattern"
                                        .to_string(),
                                )
                            }
                        };
                        let value = self
                            .builder
                            .build_load(llvm_type, value_slot, "match_load")
                            .map_err(|error| format!("cannot load match value: {error}"))?;
                        let pattern = self.gen_expr(expression)?;
                        let ordering_result =
                            self.gen_operator_call(ordering, vec![value, pattern])?;
                        let equality_result =
                            self.gen_operator_call(equality, vec![value, pattern])?;
                        let combined = self.or_booleans(ordering_result, equality_result)?;
                        (combined.into_int_value(), None)
                    }
                    Some(MatchPatternInfo::IsClass { type_id, .. }) => {
                        let pointer_type = self.context.ptr_type(AddressSpace::default());
                        let instance = self
                            .builder
                            .build_load(pointer_type, value_slot, "class_value")
                            .map_err(|error| format!("cannot load class value: {error}"))?
                            .into_pointer_value();
                        let condition = self.emit_type_check(instance, type_id)?;
                        (condition, pattern_info)
                    }
                    Some(MatchPatternInfo::IsFloatSpecial { .. }) => {
                        let value = self
                            .builder
                            .build_load(llvm_type, value_slot, "match_float")
                            .map_err(|error| format!("cannot load match value: {error}"))?
                            .into_float_value();
                        let condition = self
                            .builder
                            .build_float_compare(
                                FloatPredicate::UNO,
                                value,
                                value,
                                "is_not_a_number",
                            )
                            .map_err(|error| format!("cannot compare: {error}"))?;
                        (condition, pattern_info)
                    }
                    None => {
                        let value = self
                            .builder
                            .build_load(llvm_type, value_slot, "match_load")
                            .map_err(|error| format!("cannot load match value: {error}"))?;
                        let condition: IntValue<'ctx> = match &case.pattern {
                            None | Some(Pattern::Wildcard) => {
                                self.context.bool_type().const_int(1, false)
                            }
                            Some(Pattern::Equal(expression)) => {
                                let pattern = self.gen_expr(*expression)?;
                                self.gen_pattern_comparison(
                                    BinaryOp::Equal,
                                    value,
                                    pattern,
                                    value_type,
                                    *expression,
                                )?
                            }
                            Some(Pattern::Comparison {
                                operator,
                                value: pattern_value,
                                ..
                            }) => {
                                let pattern = self.gen_expr(*pattern_value)?;
                                let op = match operator {
                                    crate::lexer::TokenKind::NotEquals => BinaryOp::NotEqual,
                                    crate::lexer::TokenKind::Greater => BinaryOp::Greater,
                                    crate::lexer::TokenKind::Less => BinaryOp::Less,
                                    crate::lexer::TokenKind::GreaterEquals => {
                                        BinaryOp::GreaterEqual
                                    }
                                    crate::lexer::TokenKind::LessEquals => BinaryOp::LessEqual,
                                    _ => {
                                        return Err("unsupported match comparison".to_string());
                                    }
                                };
                                self.gen_pattern_comparison(
                                    op,
                                    value,
                                    pattern,
                                    value_type,
                                    *pattern_value,
                                )?
                            }
                            Some(Pattern::Is { .. }) => {
                                return Err("unresolved is pattern".to_string());
                            }
                        };
                        (condition, None)
                    }
                };

            let condition = self.as_boolean_i1(condition);
            let bind_block = self.context.append_basic_block(function, "match_bind");
            self.builder
                .build_conditional_branch(condition, bind_block, next_block)
                .map_err(|error| format!("cannot branch: {error}"))?;

            // Pattern bindings are visible to the guard (§5.9.6).
            self.builder.position_at_end(bind_block);
            if let Some(binding) = binding {
                self.emit_pattern_binding(&binding, value_slot)?;
            }
            let mut branch_condition = None;
            if let Some(guard) = case.guard {
                let guard_value = self.gen_expr(guard)?.into_int_value();
                branch_condition = Some(self.as_boolean_i1(guard_value));
            }
            match branch_condition {
                Some(condition) => self
                    .builder
                    .build_conditional_branch(condition, case_block, next_block)
                    .map_err(|error| format!("cannot branch: {error}"))?,
                None => self
                    .builder
                    .build_unconditional_branch(case_block)
                    .map_err(|error| format!("cannot branch: {error}"))?,
            };

            self.builder.position_at_end(case_block);
            // A `match` is a logical control flow statement (§5.9.1): `break`
            // leaves the match and `continue` skips the rest of the case and
            // retries the following cases (§5.9.6).
            self.loops.push(LoopInfo {
                label: statement.label.clone(),
                break_block: end_block,
                continue_block: next_block,
            });
            self.gen_block_contents(case.body)?;
            self.loops.pop();
            if self
                .builder
                .get_insert_block()
                .is_some_and(|block| block.get_terminator().is_none())
            {
                self.builder
                    .build_unconditional_branch(end_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
            self.builder.position_at_end(next_block);
        }
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end_block);
        Ok(())
    }

    fn emit_pattern_binding(
        &mut self,
        binding: &MatchPatternInfo,
        value_slot: PointerValue<'ctx>,
    ) -> Result<(), String> {
        match binding {
            MatchPatternInfo::Operator { .. }
            | MatchPatternInfo::DerivedNotEqual { .. }
            | MatchPatternInfo::DerivedComparison { .. } => Ok(()),
            MatchPatternInfo::IsVariant {
                type_id,
                state,
                binding,
            } => {
                let Some(binding) = binding else {
                    return Ok(());
                };
                let slot = *self
                    .local_slots
                    .get(binding)
                    .ok_or_else(|| "missing binding slot".to_string())?;
                let Type::Named(index) = self.sema.types.get(*type_id).clone() else {
                    return Err("variant pattern requires a variant".to_string());
                };
                let (payload_type, payload_offset) = {
                    let state = self.sema.type_defs[index as usize]
                        .variant_states
                        .get(*state as usize)
                        .ok_or_else(|| "missing variant state".to_string())?;
                    (
                        state.payload,
                        self.sema.type_defs[index as usize].payload_offset,
                    )
                };
                let Some(payload_type) = payload_type else {
                    return Ok(());
                };
                let payload_llvm = self.llvm_type(payload_type)?;
                let payload_address = self.address_with_size(
                    value_slot,
                    1,
                    self.context.i64_type().const_int(payload_offset, false),
                )?;
                let payload = self
                    .builder
                    .build_load(payload_llvm, payload_address, "payload")
                    .map_err(|error| format!("cannot load payload: {error}"))?;
                self.builder
                    .build_store(slot, payload)
                    .map_err(|error| format!("cannot bind payload: {error}"))?;
                Ok(())
            }
            MatchPatternInfo::IsFloatSpecial { .. } => Ok(()),
            MatchPatternInfo::IsClass { binding, .. } => {
                let Some(binding) = binding else {
                    return Ok(());
                };
                let slot = *self
                    .local_slots
                    .get(binding)
                    .ok_or_else(|| "missing binding slot".to_string())?;
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let instance = self
                    .builder
                    .build_load(pointer_type, value_slot, "class_value")
                    .map_err(|error| format!("cannot load class value: {error}"))?;
                self.builder
                    .build_store(slot, instance)
                    .map_err(|error| format!("cannot bind class value: {error}"))?;
                Ok(())
            }
        }
    }

    /// Emits an RTTI membership test for a class value, returning an i1.
    fn gen_interface_call(
        &mut self,
        receiver: PointerValue<'ctx>,
        interface_index: u32,
        method: u32,
        arguments: &[inkwell::values::BasicMetadataValueEnum<'ctx>],
    ) -> Result<CallSiteValue<'ctx>, String> {
        let method_list = self.sema.type_defs[interface_index as usize]
            .method_list
            .clone();
        let slot = method_list
            .iter()
            .position(|entry| *entry == method)
            .ok_or_else(|| "interface method is not part of the interface".to_string())?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let typeinfo = self
            .load_pointer_at(receiver, self.pointer_byte_offset(1))?
            .into_pointer_value();
        let table = self
            .load_pointer_at(typeinfo, self.pointer_byte_offset(2))?
            .into_pointer_value();
        let target = self
            .typeinfo_globals
            .get(&interface_index)
            .ok_or_else(|| "missing interface type information".to_string())?
            .as_pointer_value();
        let function = self.current_llvm_function()?;
        let loop_block = self.context.append_basic_block(function, "iface_loop");
        let compare_block = self.context.append_basic_block(function, "iface_compare");
        let advance_block = self.context.append_basic_block(function, "iface_advance");
        let found_block = self.context.append_basic_block(function, "iface_found");
        let fail_block = self.context.append_basic_block(function, "iface_fail");
        let end_block = self.context.append_basic_block(function, "iface_end");
        let current_slot = self
            .builder
            .build_alloca(pointer_type, "iface_table")
            .map_err(|error| format!("cannot allocate interface state: {error}"))?;
        self.builder
            .build_store(current_slot, table)
            .map_err(|error| format!("cannot store interface state: {error}"))?;
        let callee_slot = self
            .builder
            .build_alloca(pointer_type, "iface_callee")
            .map_err(|error| format!("cannot allocate interface callee: {error}"))?;
        self.builder
            .build_store(callee_slot, pointer_type.const_zero())
            .map_err(|error| format!("cannot store interface callee: {error}"))?;
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(loop_block);
        let current = self
            .builder
            .build_load(pointer_type, current_slot, "table")
            .map_err(|error| format!("cannot load interface table: {error}"))?
            .into_pointer_value();
        let entry = self.load_pointer_at(current, 0)?.into_pointer_value();
        let is_null = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                entry,
                pointer_type.const_zero(),
                "iface_null",
            )
            .map_err(|error| format!("cannot compare interface entry: {error}"))?;
        self.builder
            .build_conditional_branch(is_null, fail_block, compare_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(compare_block);
        let matches = self
            .builder
            .build_int_compare(IntPredicate::EQ, entry, target, "iface_match")
            .map_err(|error| format!("cannot compare interface type: {error}"))?;
        self.builder
            .build_conditional_branch(matches, found_block, advance_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(advance_block);
        let next = self.address_with_size(
            current,
            1,
            self.context
                .i64_type()
                .const_int(self.pointer_byte_offset(2), false),
        )?;
        self.builder
            .build_store(current_slot, next)
            .map_err(|error| format!("cannot store interface state: {error}"))?;
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(found_block);
        let vtable = self
            .load_pointer_at(current, self.pointer_byte_offset(1))?
            .into_pointer_value();
        let slot_address = self.address_with_size(
            vtable,
            self.pointer_byte_offset(1),
            self.context.i64_type().const_int(slot as u64, false),
        )?;
        let callee = self
            .builder
            .build_load(pointer_type, slot_address, "iface_callee_load")
            .map_err(|error| format!("cannot load interface callee: {error}"))?;
        self.builder
            .build_store(callee_slot, callee)
            .map_err(|error| format!("cannot store interface callee: {error}"))?;
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(fail_block);
        let abort = self.module.get_function("abort").unwrap_or_else(|| {
            let signature = self.context.void_type().fn_type(&[], false);
            self.module.add_function("abort", signature, None)
        });
        self.builder
            .build_call(abort, &[], "")
            .map_err(|error| format!("cannot call abort: {error}"))?;
        self.builder
            .build_unreachable()
            .map_err(|error| format!("cannot terminate: {error}"))?;
        self.builder.position_at_end(end_block);
        let callee = self
            .builder
            .build_load(pointer_type, callee_slot, "iface_callee")
            .map_err(|error| format!("cannot load interface callee: {error}"))?
            .into_pointer_value();
        let signature = self.function_type(method)?;
        let call_site = self
            .builder
            .build_indirect_call(signature, callee, arguments, "interface_call")
            .map_err(|error| format!("cannot dispatch interface call: {error}"))?;
        if let Some(convention) = self.sema.functions[method as usize].calling_convention {
            if let Some(cc) = llvm_calling_convention(convention) {
                call_site.set_call_convention(cc);
            }
        }
        Ok(call_site)
    }

    /// Emits an RTTI search through a class's interface tables.
    fn emit_interface_check(
        &mut self,
        instance: PointerValue<'ctx>,
        interface_index: u32,
    ) -> Result<IntValue<'ctx>, String> {
        let typeinfo = self
            .load_pointer_at(instance, self.pointer_byte_offset(1))?
            .into_pointer_value();
        self.emit_interface_from_typeinfo(typeinfo, interface_index)
    }

    /// Emits an interface-table search starting from a typeinfo pointer.
    fn emit_interface_from_typeinfo(
        &mut self,
        typeinfo: PointerValue<'ctx>,
        interface_index: u32,
    ) -> Result<IntValue<'ctx>, String> {
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let target = self
            .typeinfo_globals
            .get(&interface_index)
            .ok_or_else(|| "missing interface type information".to_string())?
            .as_pointer_value();
        let result_slot = self
            .builder
            .build_alloca(self.context.bool_type(), "iface_result")
            .map_err(|error| format!("cannot allocate result: {error}"))?;
        self.builder
            .build_store(result_slot, self.context.bool_type().const_zero())
            .map_err(|error| format!("cannot store result: {error}"))?;
        let typeinfo_slot = self
            .builder
            .build_alloca(pointer_type, "iface_typeinfo")
            .map_err(|error| format!("cannot allocate interface state: {error}"))?;
        self.builder
            .build_store(typeinfo_slot, typeinfo)
            .map_err(|error| format!("cannot store interface state: {error}"))?;
        let function = self.current_llvm_function()?;
        let outer = self.context.append_basic_block(function, "iface_outer");
        let outer_next = self.context.append_basic_block(function, "iface_next_type");
        let table_loop = self
            .context
            .append_basic_block(function, "iface_table_loop");
        let table_advance = self
            .context
            .append_basic_block(function, "iface_table_next");
        let table_next_type = self
            .context
            .append_basic_block(function, "iface_next_table");
        let found = self.context.append_basic_block(function, "iface_found");
        let end = self.context.append_basic_block(function, "iface_end");
        let table_slot = self
            .builder
            .build_alloca(pointer_type, "iface_table_ptr")
            .map_err(|error| format!("cannot allocate interface state: {error}"))?;
        let current_type_slot = self
            .builder
            .build_alloca(pointer_type, "iface_current_type")
            .map_err(|error| format!("cannot allocate interface state: {error}"))?;
        self.builder
            .build_unconditional_branch(outer)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(outer);
        let current_type = self
            .builder
            .build_load(pointer_type, typeinfo_slot, "current_type")
            .map_err(|error| format!("cannot load typeinfo: {error}"))?
            .into_pointer_value();
        self.builder
            .build_store(current_type_slot, current_type)
            .map_err(|error| format!("cannot store typeinfo: {error}"))?;
        let table = self.load_pointer_at(current_type, self.pointer_byte_offset(2))?;
        self.builder
            .build_store(table_slot, table)
            .map_err(|error| format!("cannot store interface table: {error}"))?;
        self.builder
            .build_unconditional_branch(table_loop)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(table_loop);
        let table = self
            .builder
            .build_load(pointer_type, table_slot, "table")
            .map_err(|error| format!("cannot load interface table: {error}"))?
            .into_pointer_value();
        let table_is_null = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                table,
                pointer_type.const_zero(),
                "iface_table_null",
            )
            .map_err(|error| format!("cannot compare interface table: {error}"))?;
        let table_present = self
            .context
            .append_basic_block(function, "iface_table_present");
        self.builder
            .build_conditional_branch(table_is_null, table_next_type, table_present)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(table_present);
        let entry = self.load_pointer_at(table, 0)?.into_pointer_value();
        let is_null = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                entry,
                pointer_type.const_zero(),
                "iface_null",
            )
            .map_err(|error| format!("cannot compare interface entry: {error}"))?;
        self.builder
            .build_conditional_branch(is_null, table_next_type, table_advance)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(table_advance);
        let matches = self
            .builder
            .build_int_compare(IntPredicate::EQ, entry, target, "iface_match")
            .map_err(|error| format!("cannot compare interface type: {error}"))?;
        let table_advance_next = self.context.append_basic_block(function, "iface_advance");
        self.builder
            .build_conditional_branch(matches, found, table_advance_next)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(table_advance_next);
        let next = self.address_with_size(
            table,
            1,
            self.context
                .i64_type()
                .const_int(self.pointer_byte_offset(2), false),
        )?;
        self.builder
            .build_store(table_slot, next)
            .map_err(|error| format!("cannot store interface table: {error}"))?;
        self.builder
            .build_unconditional_branch(table_loop)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(table_next_type);
        let current_type = self
            .builder
            .build_load(pointer_type, current_type_slot, "current_type")
            .map_err(|error| format!("cannot load typeinfo: {error}"))?;
        let base_typeinfo = self.load_pointer_at(
            current_type.into_pointer_value(),
            self.pointer_byte_offset(1),
        )?;
        let is_null = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                base_typeinfo.into_pointer_value(),
                pointer_type.const_zero(),
                "base_null",
            )
            .map_err(|error| format!("cannot compare base typeinfo: {error}"))?;
        self.builder
            .build_conditional_branch(is_null, end, outer_next)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(outer_next);
        self.builder
            .build_store(typeinfo_slot, base_typeinfo)
            .map_err(|error| format!("cannot store typeinfo: {error}"))?;
        self.builder
            .build_unconditional_branch(outer)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(found);
        self.builder
            .build_store(result_slot, self.context.bool_type().const_int(1, false))
            .map_err(|error| format!("cannot store result: {error}"))?;
        self.builder
            .build_unconditional_branch(end)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end);
        Ok(self
            .builder
            .build_load(self.context.bool_type(), result_slot, "iface_result")
            .map_err(|error| format!("cannot load result: {error}"))?
            .into_int_value())
    }

    fn emit_type_check(
        &mut self,
        instance: PointerValue<'ctx>,
        target_type: TypeId,
    ) -> Result<IntValue<'ctx>, String> {
        let Type::Named(target_index) = self.sema.types.get(target_type).clone() else {
            return Err("is target must be a class".to_string());
        };
        if self.sema.type_defs[target_index as usize].kind == TypeDefKind::Interface {
            return self.emit_interface_check(instance, target_index);
        }
        let target_global = *self
            .typeinfo_globals
            .get(&target_index)
            .ok_or_else(|| "missing target type information".to_string())?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let current_typeinfo = self
            .load_pointer_at(instance, self.pointer_byte_offset(1))?
            .into_pointer_value();
        let current_slot = self
            .builder
            .build_alloca(pointer_type, "is_current")
            .map_err(|error| format!("cannot allocate is state: {error}"))?;
        self.builder
            .build_store(current_slot, current_typeinfo)
            .map_err(|error| format!("cannot store is state: {error}"))?;
        let result_slot = self
            .builder
            .build_alloca(self.context.bool_type(), "is_result")
            .map_err(|error| format!("cannot allocate is result: {error}"))?;
        self.builder
            .build_store(result_slot, self.context.bool_type().const_zero())
            .map_err(|error| format!("cannot store is result: {error}"))?;
        let function = self.current_llvm_function()?;
        let loop_block = self.context.append_basic_block(function, "is_loop");
        let advance_block = self.context.append_basic_block(function, "is_base");
        let true_block = self.context.append_basic_block(function, "is_true");
        let end_block = self.context.append_basic_block(function, "is_end");
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(loop_block);
        let current = self
            .builder
            .build_load(pointer_type, current_slot, "current")
            .map_err(|error| format!("cannot load is state: {error}"))?
            .into_pointer_value();
        let matches = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                current,
                target_global.as_pointer_value(),
                "is_match",
            )
            .map_err(|error| format!("cannot compare types: {error}"))?;
        self.builder
            .build_conditional_branch(matches, true_block, advance_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(advance_block);
        let is_null = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                current,
                pointer_type.const_zero(),
                "is_null",
            )
            .map_err(|error| format!("cannot compare types: {error}"))?;
        let next_block = self.context.append_basic_block(function, "is_next");
        self.builder
            .build_conditional_branch(is_null, end_block, next_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(next_block);
        let base_typeinfo = self.load_pointer_at(current, self.pointer_byte_offset(1))?;
        self.builder
            .build_store(current_slot, base_typeinfo)
            .map_err(|error| format!("cannot store is state: {error}"))?;
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(true_block);
        self.builder
            .build_store(result_slot, self.context.bool_type().const_int(1, false))
            .map_err(|error| format!("cannot store is result: {error}"))?;
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end_block);
        Ok(self
            .builder
            .build_load(self.context.bool_type(), result_slot, "is_result")
            .map_err(|error| format!("cannot load is result: {error}"))?
            .into_int_value())
    }

    // -- expressions -------------------------------------------------------

    /// Materialises a literal through memory while generating a no-optimize
    /// expression, so the IR builder cannot constant-fold the marked expression
    /// (§14.3.1). The enclosing function is `optnone`, so no later pass folds
    /// these loads either.
    fn verbatim_materialize(
        &mut self,
        value: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if self.verbatim_expression_depth == 0 {
            return Ok(value);
        }
        let llvm_type = value.get_type();
        let slot = self
            .builder
            .build_alloca(llvm_type, "verbatim_temp")
            .map_err(|error| format!("cannot allocate verbatim temporary: {error}"))?;
        self.builder
            .build_store(slot, value)
            .map_err(|error| format!("cannot store verbatim temporary: {error}"))?;
        self.builder
            .build_load(llvm_type, slot, "verbatim_value")
            .map_err(|error| format!("cannot load verbatim temporary: {error}"))
    }

    fn gen_expr(&mut self, node: NodeId) -> Result<BasicValueEnum<'ctx>, String> {
        match self.ast.node(node).kind.clone() {
            NodeKind::IntegerLiteral(literal_value) => {
                let ty = self.type_of(node);
                let value = literal::decode_integer(&literal_value.raw)
                    .map_err(|message| format!("invalid integer literal: {message}"))?;
                if let Type::Decimal { bytes } = self.sema.types.get(ty).clone() {
                    return self.gen_decimal_integer_literal(bytes, value as i64);
                }
                let llvm_type = self.llvm_type(ty)?;
                // An integer literal may be inferred as a floating-point type by
                // the surrounding context (§2.7.1), e.g. Constructor(0, 0, 0)
                // with float parameters.
                let literal = match llvm_type {
                    inkwell::types::BasicTypeEnum::IntType(int_type) => {
                        int_type.const_int(value as u64, false).into()
                    }
                    inkwell::types::BasicTypeEnum::FloatType(float_type) => {
                        float_type.const_float(value as f64).into()
                    }
                    _ => {
                        return Err("integer literal must have an integer or float type".to_string())
                    }
                };
                self.verbatim_materialize(literal)
            }
            NodeKind::FloatLiteral(literal_value) => {
                let ty = self.type_of(node);
                if let Type::Decimal { bytes } = self.sema.types.get(ty).clone() {
                    return self.gen_decimal_float_literal(&literal_value.raw, bytes);
                }
                let llvm_type = self.llvm_type(ty)?;
                let value = literal::decode_float(&literal_value.raw)
                    .map_err(|message| format!("invalid float literal: {message}"))?;
                let literal = llvm_type.into_float_type().const_float(value).into();
                self.verbatim_materialize(literal)
            }
            NodeKind::CharacterLiteral(literal_value) => {
                let ty = self.type_of(node);
                let llvm_type = self.llvm_type(ty)?;
                let decoded = literal::decode_character(&literal_value.raw)
                    .map_err(|message| format!("invalid character literal: {message}"))?;
                Ok(llvm_type
                    .into_int_type()
                    .const_int(u64::from(u32::from(decoded.character)), false)
                    .into())
            }
            NodeKind::StringLiteral(literal_value)
            | NodeKind::VerbatimStringLiteral(literal_value) => {
                self.gen_string_literal(node, &literal_value.raw)
            }
            NodeKind::BooleanLiteral(value) => {
                let literal = self
                    .context
                    .i8_type()
                    .const_int(u64::from(value), false)
                    .into();
                self.verbatim_materialize(literal)
            }
            NodeKind::FloatSpecialLiteral(literal) => {
                if literal.decimal {
                    let int_type = self.llvm_type(self.type_of(node))?.into_int_type();
                    let high: u64 = if literal.infinite {
                        0x7800_0000_0000_0000
                    } else {
                        0x7c00_0000_0000_0000
                    };
                    let value = match literal.bytes {
                        4 => int_type.const_int(high >> 32, false),
                        8 => int_type.const_int(high, false),
                        _ => {
                            let shift = int_type.const_int(64, false);
                            let high_value = int_type.const_int(high, false);
                            high_value.const_shl(shift)
                        }
                    };
                    Ok(value.into())
                } else {
                    let llvm_type = self.llvm_type(self.type_of(node))?.into_float_type();
                    let value = if literal.infinite {
                        f64::INFINITY
                    } else {
                        f64::NAN
                    };
                    Ok(llvm_type.const_float(value).into())
                }
            }
            NodeKind::UninitializedLiteral => {
                let ty = self.type_of(node);
                self.zero_value(ty)
            }
            NodeKind::Name(_) | NodeKind::MemberAccess(_) | NodeKind::PointerMemberAccess(_) => {
                self.gen_value_from_resolution(node)
            }
            NodeKind::This | NodeKind::Base => self.gen_this_value(),
            NodeKind::Index(index) => self.gen_index_expr(node, &index),
            NodeKind::Call(call) => self.gen_call_expr(node, &call),
            NodeKind::Cast(cast) => self.gen_cast_expr(node, &cast),
            NodeKind::Unary(unary) => self.gen_unary_expr(node, &unary),
            NodeKind::Binary(binary) => self.gen_binary_expr(node, &binary),
            NodeKind::Is(is_expression) => self.gen_is_expr(node, &is_expression),
            NodeKind::Conditional(conditional) => self.gen_conditional_expr(node, &conditional),
            NodeKind::Coalesce(coalesce) => self.gen_coalesce_expr(node, &coalesce),
            NodeKind::FunctionLiteral(_) => {
                let index = *self
                    .sema
                    .function_literals
                    .get(&node)
                    .ok_or_else(|| "missing function literal".to_string())?;
                Ok(self.literal_closure(index)?.into())
            }
            NodeKind::ArrayLiteral(literal_value) => self.gen_array_literal(node, &literal_value),
            NodeKind::VerbatimExpression(inner) => {
                // A no-optimize expression forbids optimisation and constant
                // folding of the marked expression (§14.3.1).
                self.current_function_verbatim = true;
                self.verbatim_expression_depth += 1;
                let value = self.gen_expr(inner);
                self.verbatim_expression_depth -= 1;
                value
            }
            NodeKind::CompileTimeExpr(inner) => {
                // Compile-time expressions are emitted as their end product
                // (§11.4); only non-integer results fall back to the inner
                // expression.
                if let Some(value) = self.sema.compile_time_values.get(&node).copied() {
                    if let inkwell::types::BasicTypeEnum::IntType(int_type) =
                        self.llvm_type(self.type_of(node))?
                    {
                        let bits = int_type.get_bit_width() as u128;
                        let mask = if bits >= 128 {
                            u128::MAX
                        } else {
                            (1u128 << bits) - 1
                        };
                        let normalized = (value as u128 & mask) as u64;
                        Ok(int_type.const_int(normalized, value < 0).into())
                    } else {
                        self.gen_expr(inner)
                    }
                } else {
                    self.gen_expr(inner)
                }
            }
            _ => Err("unsupported expression in code generation".to_string()),
        }
    }

    /// Emits a frozen `EnvironmentFacts` constant (§11.9.3).
    fn gen_environment_facts_value(
        &mut self,
        node: NodeId,
        host: bool,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let (platform, architecture) = if host {
            (
                crate::sema::Sema::platform_kind_for_triple(Some(crate::HOST_TRIPLE)),
                crate::sema::Sema::architecture_kind_for_triple(Some(crate::HOST_TRIPLE)),
            )
        } else {
            (
                crate::sema::Sema::platform_kind_for_triple(self.options.target.as_deref()),
                crate::sema::Sema::architecture_kind_for_triple(self.options.target.as_deref()),
            )
        };
        let struct_type = match self.llvm_type(self.type_of(node))? {
            BasicTypeEnum::StructType(struct_type) => struct_type,
            _ => return Err("EnvironmentFacts is not a structure type".to_string()),
        };
        let i32_type = self.context.i32_type();
        let value = struct_type.const_named_struct(&[
            i32_type.const_int(u64::from(platform), false).into(),
            i32_type.const_int(u64::from(architecture), false).into(),
        ]);
        Ok(value.into())
    }

    fn gen_value_from_resolution(&mut self, node: NodeId) -> Result<BasicValueEnum<'ctx>, String> {
        let ty = self.type_of(node);
        match self.sema.resolutions[node as usize].clone() {
            Some(Resolution::Local(local)) => {
                let info = self
                    .local_info(local)
                    .ok_or_else(|| "missing local information".to_string())?;
                if let Storage::Capture(capture_index) = info.storage {
                    let capture = self.sema.functions[self.current_function as usize]
                        .captures
                        .get(capture_index as usize)
                        .cloned()
                        .ok_or_else(|| "missing capture information".to_string())?;
                    let env_slot = self
                        .current_env_slot
                        .ok_or_else(|| "missing environment".to_string())?;
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let environment = self
                        .builder
                        .build_load(pointer_type, env_slot, "environment")
                        .map_err(|error| format!("cannot load environment: {error}"))?
                        .into_pointer_value();
                    let address = self.address_with_size(
                        environment,
                        1,
                        self.context.i64_type().const_int(capture.offset, false),
                    )?;
                    let llvm_type = self.llvm_type(capture.ty)?;
                    return self
                        .builder
                        .build_load(llvm_type, address, "captured")
                        .map_err(|error| format!("cannot load captured value: {error}"));
                }
                let slot = *self
                    .local_slots
                    .get(&local)
                    .ok_or_else(|| "missing local slot".to_string())?;
                if info.storage == Storage::Reference {
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let pointer = self
                        .builder
                        .build_load(pointer_type, slot, "reference")
                        .map_err(|error| format!("cannot load reference: {error}"))?;
                    let llvm_type = self.llvm_type(ty)?;
                    return self
                        .builder
                        .build_load(llvm_type, pointer.into_pointer_value(), "referenced")
                        .map_err(|error| format!("cannot load referenced value: {error}"));
                }
                if info.storage == Storage::Heap {
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let pointer = self
                        .builder
                        .build_load(pointer_type, slot, "heap_pointer")
                        .map_err(|error| format!("cannot load heap pointer: {error}"))?;
                    if matches!(self.sema.types.get(ty), Type::Named(index) if self.sema.type_defs[*index as usize].kind == TypeDefKind::Class)
                    {
                        return Ok(pointer);
                    }
                    let instance_type = self.instance_llvm_type(ty)?;
                    return self
                        .builder
                        .build_load(instance_type, pointer.into_pointer_value(), "heap_value")
                        .map_err(|error| format!("cannot load heap value: {error}"));
                }
                let llvm_type = self.llvm_type(ty)?;
                self.builder
                    .build_load(llvm_type, slot, "local")
                    .map_err(|error| format!("cannot load local: {error}"))
            }
            Some(Resolution::Global(global)) => {
                let global = *self
                    .globals
                    .get(&global)
                    .ok_or_else(|| "missing global".to_string())?;
                let llvm_type = self.llvm_type(ty)?;
                self.builder
                    .build_load(llvm_type, global.as_pointer_value(), "global")
                    .map_err(|error| format!("cannot load global: {error}"))
            }
            Some(Resolution::EnumMember { type_id, index }) => {
                let underlying = self.enum_underlying(type_id)?;
                let Type::Named(type_index) = self.sema.types.get(type_id) else {
                    return Err("enumeration member requires an enumeration type".to_string());
                };
                let value =
                    self.sema.type_defs[*type_index as usize].enum_members[index as usize].1;
                let llvm_type = self.llvm_type(underlying)?;
                Ok(llvm_type
                    .into_int_type()
                    .const_int(value as u64, true)
                    .into())
            }
            Some(Resolution::Field { .. }) => self.gen_field_load(node),
            Some(Resolution::ThisField { type_id, index }) => {
                let pointer = self.gen_this_field_pointer(type_id, index)?;
                let llvm_type = self.llvm_type(self.type_of(node))?;
                self.builder
                    .build_load(llvm_type, pointer, "field")
                    .map_err(|error| format!("cannot load field: {error}"))
            }
            Some(Resolution::InterfaceConstant { interface, slot }) => {
                self.gen_interface_constant_load(node, interface, slot)
            }
            Some(Resolution::CompileTimeObjectCopy { name, ty }) => {
                self.gen_compile_time_object_copy(node, &name, ty)
            }
            Some(Resolution::CompileTimeArrayCopy { name, ty }) => {
                self.gen_compile_time_array_copy(&name, ty)
            }
            Some(Resolution::CompileTimeBytesCopy { name, ty }) => {
                self.gen_compile_time_bytes_copy(&name, ty)
            }
            Some(Resolution::Operator { .. })
            | Some(Resolution::DerivedNotEqual { .. })
            | Some(Resolution::DerivedComparison { .. })
            | Some(Resolution::Indexer { .. })
            | Some(Resolution::Conversion { .. }) => {
                Err("operator resolution is lowered by its enclosing expression".to_string())
            }
            Some(Resolution::This) | Some(Resolution::Base) => self.gen_this_value(),
            Some(Resolution::Construct { .. })
            | Some(Resolution::ConstructVariant { .. })
            | Some(Resolution::ConstructUnion { .. }) => self.gen_construction(node),
            Some(Resolution::FreeAccessor {
                getter,
                local_backing,
                ..
            }) => {
                let getter = getter.ok_or_else(|| "accessor is write-only".to_string())?;
                let function = *self
                    .functions
                    .get(&getter)
                    .ok_or_else(|| "missing accessor getter".to_string())?;
                let arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                    if let Some(local) = local_backing {
                        let slot = *self
                            .local_slots
                            .get(&local)
                            .ok_or_else(|| "missing backing slot".to_string())?;
                        vec![slot.into()]
                    } else {
                        Vec::new()
                    };
                let call = self
                    .builder
                    .build_call(function, &arguments, "accessor_get")
                    .map_err(|error| format!("cannot call accessor: {error}"))?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(value) => Ok(value),
                    ValueKind::Instruction(_) => {
                        Err("accessor getter returns no value".to_string())
                    }
                }
            }
            Some(Resolution::Accessor { getter, .. }) => {
                let getter = getter.ok_or_else(|| "accessor is write-only".to_string())?;
                // Static accessors are parameterless functions (§9.15).
                if self.sema.functions[getter as usize].parameters.is_empty() {
                    let function = *self
                        .functions
                        .get(&getter)
                        .ok_or_else(|| "missing static accessor getter".to_string())?;
                    let call = self
                        .builder
                        .build_call(function, &[], "static_accessor_get")
                        .map_err(|error| format!("cannot call accessor: {error}"))?;
                    return match call.try_as_basic_value() {
                        ValueKind::Basic(value) => Ok(value),
                        ValueKind::Instruction(_) => {
                            Err("accessor getter produced no value".to_string())
                        }
                    };
                }
                let NodeKind::MemberAccess(access) = self.ast.node(node).kind.clone() else {
                    return Err("accessor access requires a member access".to_string());
                };
                let receiver = self.gen_instance_pointer(access.base)?;
                let receiver_type = self.type_of(access.base);
                let call = self.gen_method_dispatch(getter, receiver_type, receiver, Vec::new())?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(value) => Ok(value),
                    ValueKind::Instruction(_) => {
                        Err("accessor getter produced no value".to_string())
                    }
                }
            }
            Some(Resolution::VariantState { type_id, state }) => {
                self.gen_variant_state_value(type_id, state)
            }
            Some(Resolution::UnionMember { .. }) => {
                let pointer = self
                    .gen_lvalue(node)?
                    .ok_or_else(|| "union member is not addressable".to_string())?;
                let llvm_type = self.llvm_type(self.type_of(node))?;
                self.builder
                    .build_load(llvm_type, pointer, "union_member")
                    .map_err(|error| format!("cannot load union member: {error}"))
            }
            Some(Resolution::CompileTimeNoOp) => Ok(self.context.i8_type().const_zero().into()),
            Some(Resolution::Constant { ty, value }) => {
                let llvm_type = self.llvm_type(ty)?.into_int_type();
                Ok(llvm_type.const_int(value as u64, false).into())
            }
            Some(Resolution::TopLevelConstant { name }) => self.gen_top_level_constant(node, &name),
            Some(Resolution::SizeOf { ty }) => {
                let size = self.sema.size_align(ty).0;
                let llvm_type = self.llvm_type(self.type_of(node))?.into_int_type();
                Ok(llvm_type.const_int(size, false).into())
            }
            Some(Resolution::EnvironmentFacts { host }) => {
                self.gen_environment_facts_value(node, host)
            }
            Some(Resolution::EnvironmentFactsQuery {
                base,
                architecture,
                expected,
            }) => {
                let base_value = self.gen_expr(base)?;
                let BasicValueEnum::StructValue(facts) = base_value else {
                    return Err("environment facts query requires a facts value".to_string());
                };
                let field = self
                    .builder
                    .build_extract_value(facts, u32::from(architecture), "facts_field")
                    .map_err(|error| format!("cannot read environment facts: {error}"))?;
                let expected = self
                    .context
                    .i32_type()
                    .const_int(u64::from(expected), false);
                let result = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        field.into_int_value(),
                        expected,
                        "facts_query",
                    )
                    .map_err(|error| format!("cannot compare environment facts: {error}"))?;
                let boolean = self
                    .builder
                    .build_int_z_extend(result, self.context.i8_type(), "facts_bool")
                    .map_err(|error| format!("cannot widen environment query: {error}"))?;
                Ok(boolean.into())
            }
            Some(Resolution::Function(index)) => Ok(self.function_value_closure(index)?.into()),
            Some(Resolution::Type(_)) | None => Err("name cannot be used as a value".to_string()),
        }
    }

    /// Emits the final value of a top-level compile-time variable (§11.4).
    fn gen_top_level_constant(
        &mut self,
        node: NodeId,
        name: &str,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let Some((value, _)) = self.sema.compile_time_variables.get(name).copied() else {
            return Err(format!("compile-time variable '{name}' has no final value"));
        };
        let llvm_type = self.llvm_type(self.type_of(node))?.into_int_type();
        Ok(llvm_type.const_int(value as u64, false).into())
    }

    fn enum_underlying(&self, ty: TypeId) -> Result<TypeId, String> {
        match self.sema.types.get(ty) {
            Type::Named(index) => self.sema.type_defs[*index as usize]
                .underlying
                .ok_or_else(|| "type has no underlying type".to_string()),
            _ => Err("expected an enumeration type".to_string()),
        }
    }

    fn gen_field_load(&mut self, node: NodeId) -> Result<BasicValueEnum<'ctx>, String> {
        let pointer = self
            .gen_lvalue(node)?
            .ok_or_else(|| "field base is not addressable".to_string())?;
        let llvm_type = self.llvm_type(self.type_of(node))?;
        self.builder
            .build_load(llvm_type, pointer, "field")
            .map_err(|error| format!("cannot load field: {error}"))
    }

    fn negate_boolean(
        &mut self,
        value: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let value = value.into_int_value();
        let width = value.get_type().get_bit_width().max(8);
        let all_ones = value.get_type().const_all_ones();
        if width == 8 {
            let negated = self
                .builder
                .build_xor(value, all_ones, "not")
                .map_err(|error| format!("cannot negate: {error}"))?;
            return Ok(negated.into());
        }
        let extended = self
            .builder
            .build_int_z_extend(value, self.context.i8_type(), "bool")
            .map_err(|error| format!("cannot extend boolean: {error}"))?;
        self.builder
            .build_xor(extended, self.context.i8_type().const_all_ones(), "not")
            .map(Into::into)
            .map_err(|error| format!("cannot negate: {error}"))
    }

    fn or_booleans(
        &mut self,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let left = self.as_boolean_i1(left.into_int_value());
        let right = self.as_boolean_i1(right.into_int_value());
        self.builder
            .build_or(left, right, "or")
            .map(Into::into)
            .map_err(|error| format!("cannot combine booleans: {error}"))
    }

    /// Calls an operator implementation with the given argument values.
    fn gen_operator_call(
        &mut self,
        method: u32,
        arguments: Vec<BasicValueEnum<'ctx>>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if self.sema.functions[method as usize]
            .parameters
            .iter()
            .any(|parameter| parameter.by_ref)
        {
            return Err(
                "a by-reference operator parameter requires addressable operands in this context"
                    .to_string(),
            );
        }
        let arguments = arguments.into_iter().map(Into::into).collect();
        self.gen_operator_call_values(method, arguments)
    }

    /// Calls an operator passing operand expressions so that by-reference
    /// parameters receive the operand address (§4.9, §8.3).
    fn gen_operator_call_nodes(
        &mut self,
        method: u32,
        operands: &[NodeId],
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let parameters = self.sema.functions[method as usize].parameters.clone();
        if parameters.len() != operands.len() {
            return Err("operator operand count mismatch".to_string());
        }
        let mut arguments = Vec::with_capacity(operands.len());
        for (parameter, operand) in parameters.iter().zip(operands.iter()) {
            if parameter.by_ref {
                let address = self.gen_lvalue(*operand)?.ok_or_else(|| {
                    "a by-reference operator parameter requires an addressable operand".to_string()
                })?;
                arguments.push(address.into());
            } else {
                arguments.push(self.gen_coerced_expr(*operand)?.into());
            }
        }
        self.gen_operator_call_values(method, arguments)
    }

    fn gen_operator_call_values(
        &mut self,
        method: u32,
        arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let function = *self
            .functions
            .get(&method)
            .ok_or_else(|| "missing operator implementation".to_string())?;
        let call = self
            .builder
            .build_call(function, &arguments, "operator")
            .map_err(|error| format!("cannot call operator: {error}"))?;
        match call.try_as_basic_value() {
            ValueKind::Basic(value) => Ok(value),
            ValueKind::Instruction(_) => Err("operator produced no value".to_string()),
        }
    }

    fn gen_index_expr(
        &mut self,
        node: NodeId,
        index: &IndexExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if let Some(Resolution::Indexer { getter, .. }) =
            self.sema.resolutions[node as usize].clone()
        {
            let getter = getter.ok_or_else(|| "indexer is write-only".to_string())?;
            let receiver = self.gen_instance_pointer(index.base)?;
            let index_value = self.gen_expr(index.index)?;
            let function = *self
                .functions
                .get(&getter)
                .ok_or_else(|| "missing indexer getter".to_string())?;
            let arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                vec![receiver.into(), index_value.into()];
            let call = self
                .builder
                .build_call(function, &arguments, "indexer")
                .map_err(|error| format!("cannot call indexer: {error}"))?;
            return match call.try_as_basic_value() {
                ValueKind::Basic(value) => Ok(value),
                ValueKind::Instruction(_) => Err("indexer produced no value".to_string()),
            };
        }
        self.gen_index_expr_impl(node, index)
    }

    fn gen_index_expr_impl(
        &mut self,
        node: NodeId,
        _index: &IndexExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let pointer = self
            .gen_lvalue(node)?
            .ok_or_else(|| "indexed value is not addressable".to_string())?;
        let llvm_type = self.llvm_type(self.type_of(node))?;
        self.builder
            .build_load(llvm_type, pointer, "element")
            .map_err(|error| format!("cannot load element: {error}"))
    }

    /// Address of the storage of a resolved local, global, `this` or `base`
    /// expression (`owner.name` reuses this too, §6.4).
    fn gen_lvalue_resolution(
        &mut self,
        node: NodeId,
    ) -> Result<Option<PointerValue<'ctx>>, String> {
        match self.sema.resolutions[node as usize].clone() {
            Some(Resolution::Local(local)) => {
                let info = self
                    .local_info(local)
                    .ok_or_else(|| "missing local information".to_string())?;
                if let Storage::Capture(capture_index) = info.storage {
                    let capture = self.sema.functions[self.current_function as usize]
                        .captures
                        .get(capture_index as usize)
                        .cloned()
                        .ok_or_else(|| "missing capture information".to_string())?;
                    let env_slot = self
                        .current_env_slot
                        .ok_or_else(|| "missing environment".to_string())?;
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let environment = self
                        .builder
                        .build_load(pointer_type, env_slot, "environment")
                        .map_err(|error| format!("cannot load environment: {error}"))?
                        .into_pointer_value();
                    let address = self.address_with_size(
                        environment,
                        1,
                        self.context.i64_type().const_int(capture.offset, false),
                    )?;
                    return Ok(Some(address));
                }
                let slot = *self
                    .local_slots
                    .get(&local)
                    .ok_or_else(|| "missing local slot".to_string())?;
                if info.storage == Storage::Reference {
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let pointer = self
                        .builder
                        .build_load(pointer_type, slot, "reference")
                        .map_err(|error| format!("cannot load reference: {error}"))?;
                    return Ok(Some(pointer.into_pointer_value()));
                }
                if info.storage == Storage::Heap {
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let pointer = self
                        .builder
                        .build_load(pointer_type, slot, "heap_pointer")
                        .map_err(|error| format!("cannot load heap pointer: {error}"))?;
                    Ok(Some(pointer.into_pointer_value()))
                } else {
                    Ok(Some(slot))
                }
            }
            Some(Resolution::Global(global)) => Ok(self
                .globals
                .get(&global)
                .map(|global| global.as_pointer_value())),
            Some(Resolution::This) | Some(Resolution::Base) => {
                let slot = self
                    .current_this_slot
                    .ok_or_else(|| "no this slot".to_string())?;
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let pointer = self
                    .builder
                    .build_load(pointer_type, slot, "this")
                    .map_err(|error| format!("cannot load this: {error}"))?;
                Ok(Some(pointer.into_pointer_value()))
            }
            Some(Resolution::ThisField { type_id, index }) => {
                self.gen_this_field_pointer(type_id, index).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Materialises an address-taken literal occurrence as a unique mutable
    /// global with whole-program lifetime (Draft 1.173 §2.6/§14.3.3).
    fn literal_lvalue(&mut self, node: NodeId) -> Result<Option<PointerValue<'ctx>>, String> {
        if let Some(global) = self.literal_globals.get(&node) {
            return Ok(Some(global.as_pointer_value()));
        }
        let ty = self.type_of(node);
        let llvm_type = self.llvm_type(ty)?;
        let initializer: Option<BasicValueEnum<'ctx>> = match self.ast.node(node).kind.clone() {
            NodeKind::IntegerLiteral(literal_value) => {
                let value = literal::decode_integer(&literal_value.raw)
                    .map_err(|message| format!("invalid integer literal: {message}"))?;
                let int_type = llvm_type.into_int_type();
                Some(int_type.const_int(value as u64, false).into())
            }
            NodeKind::BooleanLiteral(value) => Some(
                self.context
                    .i8_type()
                    .const_int(u64::from(value), false)
                    .into(),
            ),
            NodeKind::CharacterLiteral(literal_value) => {
                let decoded = literal::decode_character(&literal_value.raw)
                    .map_err(|message| format!("invalid character literal: {message}"))?;
                Some(
                    llvm_type
                        .into_int_type()
                        .const_int(u64::from(u32::from(decoded.character)), false)
                        .into(),
                )
            }
            NodeKind::FloatLiteral(literal_value) => {
                let value = literal::decode_float(&literal_value.raw)
                    .map_err(|message| format!("invalid float literal: {message}"))?;
                Some(llvm_type.into_float_type().const_float(value).into())
            }
            NodeKind::StringLiteral(literal_value)
            | NodeKind::VerbatimStringLiteral(literal_value) => {
                let decoded = literal::decode_string(&literal_value.raw)
                    .map_err(|message| format!("invalid string literal: {message}"))?;
                let BasicTypeEnum::ArrayType(array_type) = llvm_type else {
                    return Ok(None);
                };
                let int_type = array_type.get_element_type().into_int_type();
                let values: Vec<IntValue<'ctx>> = if decoded.unit_size == 1 {
                    decoded
                        .bytes
                        .iter()
                        .map(|byte| int_type.const_int(u64::from(*byte), false))
                        .collect()
                } else {
                    decoded
                        .bytes
                        .chunks(decoded.unit_size as usize)
                        .map(|chunk| {
                            let mut value = 0u64;
                            for (index, byte) in chunk.iter().enumerate() {
                                value |= u64::from(*byte) << (8 * index);
                            }
                            int_type.const_int(value, false)
                        })
                        .collect()
                };
                Some(int_type.const_array(&values).into())
            }
            NodeKind::ArrayLiteral(literal_value) => {
                let BasicTypeEnum::ArrayType(_array_type) = llvm_type else {
                    return Ok(None);
                };
                let Type::Array { element, .. } = self.sema.types.get(ty).clone() else {
                    return Ok(None);
                };
                let element_type = self.llvm_type(element)?.into_int_type();
                let mut values = Vec::new();
                for item in &literal_value.elements {
                    let ArrayElement::Value(expression) = item else {
                        return Ok(None);
                    };
                    let NodeKind::IntegerLiteral(literal) = self.ast.node(*expression).kind.clone()
                    else {
                        return Ok(None);
                    };
                    let value = literal::decode_integer(&literal.raw)
                        .map_err(|message| format!("invalid integer literal: {message}"))?;
                    values.push(element_type.const_int(value as u64, false));
                }
                Some(element_type.const_array(&values).into())
            }
            _ => return Ok(None),
        };
        let Some(initializer) = initializer else {
            return Ok(None);
        };
        let global = self
            .module
            .add_global(llvm_type, None, &format!("nsc.literal.{}", node));
        global.set_initializer(&initializer);
        self.literal_globals.insert(node, global);
        Ok(Some(global.as_pointer_value()))
    }

    fn gen_lvalue(&mut self, node: NodeId) -> Result<Option<PointerValue<'ctx>>, String> {
        if let Some(pointer) = self.literal_lvalue(node)? {
            return Ok(Some(pointer));
        }
        match self.ast.node(node).kind.clone() {
            NodeKind::This => {
                let slot = self
                    .current_this_slot
                    .ok_or_else(|| "no this slot".to_string())?;
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let pointer = self
                    .builder
                    .build_load(pointer_type, slot, "this")
                    .map_err(|error| format!("cannot load this: {error}"))?;
                Ok(Some(pointer.into_pointer_value()))
            }
            NodeKind::Name(_) => self.gen_lvalue_resolution(node),
            NodeKind::Index(index) => {
                let base_type = self.type_of(index.base);
                match self.sema.types.get(base_type).clone() {
                    Type::Array {
                        dimensions,
                        element: _,
                    } => {
                        let base_pointer = match self.gen_lvalue(index.base)? {
                            Some(pointer) => pointer,
                            None => {
                                let value = self.gen_expr(index.base)?;
                                let llvm_type = self.llvm_type(base_type)?;
                                let slot = self
                                    .builder
                                    .build_alloca(llvm_type, "array_spill")
                                    .map_err(|error| format!("cannot allocate array: {error}"))?;
                                self.builder
                                    .build_store(slot, value)
                                    .map_err(|error| format!("cannot store array: {error}"))?;
                                slot
                            }
                        };
                        let index_value = self.gen_expr(index.index)?.into_int_value();
                        let index_integer = self.as_i64(index_value)?;
                        let length = i64::try_from(dimensions.first().copied().unwrap_or(0))
                            .map_err(|_| "array is too large".to_string())?;
                        let in_bounds = self
                            .builder
                            .build_int_compare(
                                IntPredicate::ULT,
                                index_integer,
                                self.context.i64_type().const_int(length as u64, false),
                                "in_bounds",
                            )
                            .map_err(|error| format!("cannot check bounds: {error}"))?;
                        let function = self.current_llvm_function()?;
                        let ok_block = self.context.append_basic_block(function, "index_ok");
                        let fail_block = self.context.append_basic_block(function, "index_fail");
                        self.builder
                            .build_conditional_branch(in_bounds, ok_block, fail_block)
                            .map_err(|error| format!("cannot check bounds: {error}"))?;
                        self.builder.position_at_end(fail_block);
                        self.gen_runtime_throw("OutOfRangeError")?;
                        if !self.builder_terminated() {
                            self.builder
                                .build_unreachable()
                                .map_err(|error| format!("cannot trap: {error}"))?;
                        }
                        self.builder.position_at_end(ok_block);
                        let element_type = self.type_of(node);
                        let pointer =
                            self.element_address(base_pointer, element_type, index_value)?;
                        Ok(Some(pointer))
                    }
                    Type::Vla { element, length } => {
                        let base_pointer = match self.gen_lvalue(index.base)? {
                            Some(pointer) => pointer,
                            None => {
                                let value = self.gen_expr(index.base)?;
                                let llvm_type = self.llvm_type(base_type)?;
                                let slot =
                                    self.builder.build_alloca(llvm_type, "vla_spill").map_err(
                                        |error| format!("cannot allocate VLA value: {error}"),
                                    )?;
                                self.builder
                                    .build_store(slot, value)
                                    .map_err(|error| format!("cannot store VLA value: {error}"))?;
                                slot
                            }
                        };
                        let struct_type = self.llvm_type(base_type)?.into_struct_type();
                        let data_field = self
                            .builder
                            .build_struct_gep(struct_type, base_pointer, 0, "vla_data")
                            .map_err(|error| format!("cannot load VLA data: {error}"))?;
                        let pointer_type = self.context.ptr_type(AddressSpace::default());
                        let data = self
                            .builder
                            .build_load(pointer_type, data_field, "vla_buffer")
                            .map_err(|error| format!("cannot load VLA buffer: {error}"))?
                            .into_pointer_value();
                        let length_field = self
                            .builder
                            .build_struct_gep(struct_type, base_pointer, 1, "vla_length")
                            .map_err(|error| format!("cannot load VLA length: {error}"))?;
                        let length_llvm = self.llvm_type(length)?;
                        let length_value = self
                            .builder
                            .build_load(length_llvm, length_field, "vla_len")
                            .map_err(|error| format!("cannot load VLA length: {error}"))?
                            .into_int_value();
                        let length_i64 = self.as_i64(length_value)?;
                        let index_value = self.gen_expr(index.index)?.into_int_value();
                        let index_i64 = self.as_i64(index_value)?;
                        let in_bounds = self
                            .builder
                            .build_int_compare(
                                IntPredicate::ULT,
                                index_i64,
                                length_i64,
                                "vla_in_bounds",
                            )
                            .map_err(|error| format!("cannot check bounds: {error}"))?;
                        let function = self.current_llvm_function()?;
                        let ok_block = self.context.append_basic_block(function, "vla_index_ok");
                        let fail_block =
                            self.context.append_basic_block(function, "vla_index_fail");
                        self.builder
                            .build_conditional_branch(in_bounds, ok_block, fail_block)
                            .map_err(|error| format!("cannot check bounds: {error}"))?;
                        self.builder.position_at_end(fail_block);
                        self.gen_runtime_throw("OutOfRangeError")?;
                        if !self.builder_terminated() {
                            self.builder
                                .build_unreachable()
                                .map_err(|error| format!("cannot trap: {error}"))?;
                        }
                        self.builder.position_at_end(ok_block);
                        let element_type = element;
                        let pointer = self.element_address(data, element_type, index_value)?;
                        Ok(Some(pointer))
                    }
                    Type::Pointer {
                        target: Some(target),
                    } => {
                        let base = self.gen_expr(index.base)?.into_pointer_value();
                        let index_value = self.gen_expr(index.index)?.into_int_value();
                        let pointer = self.element_address(base, target, index_value)?;
                        Ok(Some(pointer))
                    }
                    _ => Err("cannot index this value".to_string()),
                }
            }
            NodeKind::MemberAccess(access) => {
                let resolution = self.sema.resolutions[node as usize].clone();
                // `owner.name` resolves to a local, global, `this` or `base`
                // storage rather than to a field (§6.4).
                if matches!(
                    resolution,
                    Some(Resolution::Local(_))
                        | Some(Resolution::Global(_))
                        | Some(Resolution::This)
                        | Some(Resolution::Base)
                ) {
                    return self.gen_lvalue_resolution(node);
                }
                let base_type = self.type_of(access.base);
                if let Some(Resolution::UnionMember { type_id, member }) = resolution {
                    let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                        return Err("union member requires a union".to_string());
                    };
                    let offset = self.sema.type_defs[index as usize]
                        .union_members
                        .get(member as usize)
                        .map_or(0, |member| member.offset);
                    let base_pointer = self.struct_or_union_address(access.base, type_id)?;
                    let address = self.address_with_size(
                        base_pointer,
                        1,
                        self.context.i64_type().const_int(offset, false),
                    )?;
                    return Ok(Some(address));
                }
                let Some(Resolution::Field { type_id, index }) = resolution else {
                    return Ok(None);
                };
                let base_is_class = matches!(
                    self.sema.types.get(base_type),
                    Type::Named(index)
                        if self.sema.type_defs[*index as usize].kind == TypeDefKind::Class
                );
                let base_pointer = if base_is_class {
                    self.gen_expr(access.base)?.into_pointer_value()
                } else {
                    self.struct_or_union_address(access.base, self.type_of(access.base))?
                };
                self.struct_field_pointer(base_pointer, type_id, index)
            }
            // An array cast to a pointer refers to the array's own storage and a
            // pointer cast to an array refers to the pointee (§3.6.1), so both
            // stay addressable instead of producing a copy.
            NodeKind::Unary(unary) if unary.op == UnaryOp::Dereference => {
                let value = self.gen_expr(unary.operand)?;
                Ok(Some(value.into_pointer_value()))
            }
            NodeKind::Cast(cast) => {
                let source = self.type_of(cast.value);
                let target = self.type_of(node);
                match (
                    self.sema.types.get(source).clone(),
                    self.sema.types.get(target).clone(),
                ) {
                    (Type::Array { .. }, Type::Pointer { .. }) => self.gen_lvalue(cast.value),
                    (Type::Pointer { .. }, Type::Array { .. }) => {
                        let pointer = self.gen_expr(cast.value)?.into_pointer_value();
                        Ok(Some(pointer))
                    }
                    _ => Ok(None),
                }
            }
            NodeKind::PointerMemberAccess(access) => {
                let Some(Resolution::Field { type_id, index }) =
                    self.sema.resolutions[node as usize].clone()
                else {
                    return Ok(None);
                };
                let base_pointer = self.gen_expr(access.base)?.into_pointer_value();
                self.struct_field_pointer(base_pointer, type_id, index)
            }
            _ => Ok(None),
        }
    }

    /// Address of element `index` inside the array or pointee starting at `base`.
    fn element_address(
        &self,
        base: PointerValue<'ctx>,
        element_type: TypeId,
        index: IntValue<'ctx>,
    ) -> Result<PointerValue<'ctx>, String> {
        let (element_size, _) = self.sema.size_align(element_type);
        self.address_with_size(base, element_size, index)
    }

    /// Address `base + index * element_size` (all sizes in bytes).
    fn address_with_size(
        &self,
        base: PointerValue<'ctx>,
        element_size: u64,
        index: IntValue<'ctx>,
    ) -> Result<PointerValue<'ctx>, String> {
        let i64_type = self.context.i64_type();
        let base_integer = self
            .builder
            .build_ptr_to_int(base, i64_type, "base_integer")
            .map_err(|error| format!("cannot convert pointer: {error}"))?;
        let index = self.as_i64(index)?;
        let size = i64_type.const_int(element_size, false);
        let offset = self
            .builder
            .build_int_mul(index, size, "offset")
            .map_err(|error| format!("cannot compute offset: {error}"))?;
        let address = self
            .builder
            .build_int_add(base_integer, offset, "address")
            .map_err(|error| format!("cannot compute address: {error}"))?;
        self.builder
            .build_int_to_ptr(
                address,
                self.context.ptr_type(AddressSpace::default()),
                "element",
            )
            .map_err(|error| format!("cannot convert address: {error}"))
    }

    /// Loads the pointer stored `offset` bytes into `base`.
    /// Byte offset of `slots` pointers for the current target (§13).
    fn pointer_byte_offset(&self, slots: u64) -> u64 {
        slots * u64::from(self.sema.types.pointer_size())
    }

    fn load_pointer_at(
        &mut self,
        base: PointerValue<'ctx>,
        offset: u64,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let address =
            self.address_with_size(base, 1, self.context.i64_type().const_int(offset, false))?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        self.builder
            .build_load(pointer_type, address, "loaded_pointer")
            .map_err(|error| format!("cannot load pointer: {error}"))
    }

    fn as_i64(&self, value: IntValue<'ctx>) -> Result<IntValue<'ctx>, String> {
        let i64_type = self.context.i64_type();
        let bits = value.get_type().get_bit_width();
        if bits == 64 {
            Ok(value)
        } else if bits < 64 {
            self.builder
                .build_int_z_extend(value, i64_type, "index64")
                .map_err(|error| format!("cannot extend index: {error}"))
        } else {
            self.builder
                .build_int_truncate(value, i64_type, "index64")
                .map_err(|error| format!("cannot truncate index: {error}"))
        }
    }

    /// Address of a structure/class/union value: its lvalue, or a spill.
    fn struct_or_union_address(
        &mut self,
        node: NodeId,
        value_type: TypeId,
    ) -> Result<PointerValue<'ctx>, String> {
        if let Some(pointer) = self.gen_lvalue(node)? {
            return Ok(pointer);
        }
        let value = self.gen_expr(node)?;
        let llvm_type = self.instance_llvm_type(value_type)?;
        let slot = self
            .builder
            .build_alloca(llvm_type, "value_spill")
            .map_err(|error| format!("cannot allocate value: {error}"))?;
        self.builder
            .build_store(slot, value)
            .map_err(|error| format!("cannot store value: {error}"))?;
        Ok(slot)
    }

    /// Materialises raw union/variant instance bytes as a constant i8 array
    /// (§11.4/§11.8).
    fn gen_compile_time_bytes_copy(
        &mut self,
        name: &str,
        ty: TypeId,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let Some((_, bytes)) = self.sema.compile_time_bytes_copies.get(name).cloned() else {
            return Err("missing compile-time byte snapshot".to_string());
        };
        let llvm_type = self.llvm_type(ty)?;
        let BasicTypeEnum::ArrayType(array_type) = llvm_type else {
            return Err("byte snapshot requires an array-like instance".to_string());
        };
        let element = self.context.i8_type();
        let length = array_type.len();
        let mut values: Vec<IntValue<'ctx>> = Vec::with_capacity(length as usize);
        for index in 0..length {
            let byte = bytes.get(index as usize).copied().unwrap_or(0);
            values.push(element.const_int(u64::from(byte), false));
        }
        Ok(element.const_array(&values).into())
    }

    /// Materialises a copyable compile-time array snapshot as an LLVM constant
    /// array (§11.4/§11.8).
    fn gen_compile_time_array_copy(
        &mut self,
        name: &str,
        ty: TypeId,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let Some((_, values)) = self.sema.compile_time_array_copies.get(name).cloned() else {
            return Err("missing compile-time array snapshot".to_string());
        };
        let Type::Array { element, .. } = self.sema.types.get(ty).clone() else {
            return Err("compile-time array copy requires an array".to_string());
        };
        let array_type = match self.llvm_type(ty)? {
            BasicTypeEnum::ArrayType(array) => array,
            _ => return Err("compile-time array copy requires an LLVM array".to_string()),
        };
        let _ = array_type;
        let element_type = self.llvm_type(element)?.into_int_type();
        let constants: Vec<_> = values
            .iter()
            .map(|value| element_type.const_int(*value as u64, false))
            .collect();
        Ok(element_type.const_array(&constants).into())
    }

    /// Materialises a copyable compile-time object snapshot as an LLVM constant
    /// struct (§11.4/§11.8).
    fn gen_compile_time_object_copy(
        &mut self,
        _node: NodeId,
        name: &str,
        ty: TypeId,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let Some((_, values)) = self.sema.compile_time_object_copies.get(name).cloned() else {
            return Err("missing compile-time object snapshot".to_string());
        };
        let Type::Named(index) = self.sema.types.get(ty).clone() else {
            return Err("compile-time object copy requires a named type".to_string());
        };
        self.gen_compile_time_copy_struct(index, "", &values)
    }

    /// Builds a nested structure constant from dotted scalar paths.
    fn gen_compile_time_copy_struct(
        &mut self,
        index: u32,
        prefix: &str,
        values: &[(String, i128)],
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let definition = self.sema.type_defs[index as usize].clone();
        let (llvm_type, semantic_to_llvm) = {
            let info = self
                .struct_types
                .get(&index)
                .ok_or_else(|| "missing struct type".to_string())?;
            (info.llvm_type, info.semantic_to_llvm.clone())
        };
        let mut constants: Vec<BasicValueEnum<'ctx>> = Vec::new();
        for field_index in 0..llvm_type.count_fields() {
            let field_type = llvm_type
                .get_field_type_at_index(field_index)
                .ok_or_else(|| "missing struct field type".to_string())?;
            constants.push(field_type.const_zero());
        }
        for (semantic, field) in definition.fields.iter().enumerate() {
            let Some(llvm_index) = semantic_to_llvm.get(semantic).copied() else {
                continue;
            };
            let path = format!("{prefix}{}", field.name);
            let value = match self.sema.types.get(field.ty).clone() {
                Type::Integer { .. } | Type::Boolean => {
                    let Some((_, value)) = values.iter().find(|(name, _)| name == &path) else {
                        continue;
                    };
                    let llvm_type = self.llvm_type(field.ty)?.into_int_type();
                    llvm_type.const_int(*value as u64, false).into()
                }
                Type::Array {
                    dimensions,
                    element,
                } => {
                    if dimensions.len() != 1 {
                        continue;
                    }
                    let element_type = self.llvm_type(element)?.into_int_type();
                    let mut elements = Vec::new();
                    let mut complete = true;
                    for position in 0..dimensions[0] {
                        let element_path = format!("{path}.{position}");
                        let Some((_, value)) =
                            values.iter().find(|(name, _)| name == &element_path)
                        else {
                            complete = false;
                            break;
                        };
                        elements.push(element_type.const_int(*value as u64, false));
                    }
                    if !complete {
                        continue;
                    }
                    element_type.const_array(&elements).into()
                }
                Type::Named(field_index) => {
                    if self.sema.type_defs[field_index as usize].kind == TypeDefKind::Enumeration {
                        let Some((_, value)) = values.iter().find(|(name, _)| name == &path) else {
                            continue;
                        };
                        let llvm_type = self.llvm_type(field.ty)?.into_int_type();
                        llvm_type.const_int(*value as u64, false).into()
                    } else {
                        self.gen_compile_time_copy_struct(field_index, &format!("{path}."), values)?
                    }
                }
                _ => continue,
            };
            constants[llvm_index as usize] = value;
        }
        Ok(llvm_type.const_named_struct(&constants).into())
    }

    /// Loads an interface value-constant slot through the instance's runtime
    /// typeinfo interface dispatch table (§3.8.3/§13.1).
    fn gen_interface_constant_load(
        &mut self,
        node: NodeId,
        interface: TypeId,
        slot: u32,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let NodeKind::MemberAccess(access) = self.ast.node(node).kind.clone() else {
            return Err("interface constant access requires a member access".to_string());
        };
        let instance = self.gen_expr(access.base)?.into_pointer_value();
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let pointer_size = u64::from(self.sema.types.pointer_size());
        let typeinfo = self
            .load_pointer_at(instance, pointer_size)?
            .into_pointer_value();
        let table = self
            .load_pointer_at(typeinfo, pointer_size * 2)?
            .into_pointer_value();
        let Type::Named(interface_index) = self.sema.types.get(interface).clone() else {
            return Err("interface constant requires an interface type".to_string());
        };
        let target = self
            .typeinfo_globals
            .get(&interface_index)
            .copied()
            .ok_or_else(|| "missing interface typeinfo".to_string())?
            .as_pointer_value();
        let function = *self
            .functions
            .get(&self.current_function)
            .ok_or_else(|| "interface constant outside a function".to_string())?;
        let slot_var = self
            .builder
            .build_alloca(pointer_type, "iface_table")
            .map_err(|error| format!("cannot allocate interface table cursor: {error}"))?;
        self.builder
            .build_store(slot_var, table)
            .map_err(|error| format!("cannot store interface table cursor: {error}"))?;
        let loop_block = self.context.append_basic_block(function, "iface_loop");
        let check_block = self.context.append_basic_block(function, "iface_check");
        let next_block = self.context.append_basic_block(function, "iface_next");
        let found_block = self.context.append_basic_block(function, "iface_found");
        let missing_block = self.context.append_basic_block(function, "iface_missing");
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(loop_block);
        let current = self
            .builder
            .build_load(pointer_type, slot_var, "iface_entry")
            .map_err(|error| format!("cannot load interface entry: {error}"))?
            .into_pointer_value();
        let iface_typeinfo = self
            .builder
            .build_load(pointer_type, current, "iface_typeinfo")
            .map_err(|error| format!("cannot load interface typeinfo: {error}"))?
            .into_pointer_value();
        let is_null = self
            .builder
            .build_is_null(iface_typeinfo, "iface_missing")
            .map_err(|error| format!("cannot test interface typeinfo: {error}"))?;
        self.builder
            .build_conditional_branch(is_null, missing_block, check_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(check_block);
        let actual = self
            .builder
            .build_ptr_to_int(iface_typeinfo, self.context.i64_type(), "iface_actual")
            .map_err(|error| format!("cannot compare interface typeinfo: {error}"))?;
        let expected = self
            .builder
            .build_ptr_to_int(target, self.context.i64_type(), "iface_expected")
            .map_err(|error| format!("cannot compare interface typeinfo: {error}"))?;
        let equal = self
            .builder
            .build_int_compare(IntPredicate::EQ, actual, expected, "iface_match")
            .map_err(|error| format!("cannot compare interface typeinfo: {error}"))?;
        self.builder
            .build_conditional_branch(equal, found_block, next_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(next_block);
        let next = self.address_with_size(
            current,
            1,
            self.context.i64_type().const_int(pointer_size * 2, false),
        )?;
        self.builder
            .build_store(slot_var, next)
            .map_err(|error| format!("cannot advance interface table: {error}"))?;
        self.builder
            .build_unconditional_branch(loop_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(missing_block);
        self.builder
            .build_unreachable()
            .map_err(|error| format!("cannot terminate missing interface: {error}"))?;
        self.builder.position_at_end(found_block);
        let vtable = self
            .load_pointer_at(current, pointer_size)?
            .into_pointer_value();
        let method_count = self.sema.type_defs[interface_index as usize]
            .method_list
            .len() as u64;
        let slot_offset = (method_count + u64::from(slot)) * pointer_size;
        let value_pointer = self.address_with_size(
            vtable,
            1,
            self.context.i64_type().const_int(slot_offset, false),
        )?;
        let value_pointer = self
            .builder
            .build_load(pointer_type, value_pointer, "iface_constant")
            .map_err(|error| format!("cannot load interface constant: {error}"))?
            .into_pointer_value();
        let llvm_type = self.llvm_type(self.type_of(node))?;
        self.builder
            .build_load(llvm_type, value_pointer, "iface_constant_value")
            .map_err(|error| format!("cannot load interface constant: {error}"))
    }

    /// Addresses a field through the current method's `this`.
    fn gen_this_field_pointer(
        &mut self,
        type_id: TypeId,
        field_index: u32,
    ) -> Result<PointerValue<'ctx>, String> {
        let slot = self
            .current_this_slot
            .ok_or_else(|| "no this slot".to_string())?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let instance = self
            .builder
            .build_load(pointer_type, slot, "this")
            .map_err(|error| format!("cannot load this: {error}"))?
            .into_pointer_value();
        self.struct_field_pointer(instance, type_id, field_index)?
            .ok_or_else(|| "missing this field".to_string())
    }

    fn struct_field_pointer(
        &mut self,
        base_pointer: PointerValue<'ctx>,
        type_id: TypeId,
        field_index: u32,
    ) -> Result<Option<PointerValue<'ctx>>, String> {
        let Type::Named(index) = self.sema.types.get(type_id).clone() else {
            return Err("field access requires a structure".to_string());
        };
        let (llvm_type, llvm_field_index) = {
            let info = self
                .struct_types
                .get(&index)
                .ok_or_else(|| "missing structure type".to_string())?;
            let field_index = *info
                .semantic_to_llvm
                .get(field_index as usize)
                .ok_or_else(|| "missing field index".to_string())?;
            (info.llvm_type, field_index)
        };
        let pointer = self
            .builder
            .build_struct_gep(llvm_type, base_pointer, llvm_field_index, "field_pointer")
            .map_err(|error| format!("cannot address field: {error}"))?;
        Ok(Some(pointer))
    }

    fn gen_string_literal(
        &mut self,
        node: NodeId,
        raw: &str,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let decoded = literal::decode_string(raw)
            .map_err(|message| format!("invalid string literal: {message}"))?;
        let ty = self.type_of(node);
        let llvm_type = self.llvm_type(ty)?;
        let BasicTypeEnum::ArrayType(array_type) = llvm_type else {
            return Err("string literal must have an array type".to_string());
        };
        let element_type = array_type.get_element_type();
        let int_type = element_type.into_int_type();
        if decoded.unit_size == 1 {
            let values: Vec<IntValue<'ctx>> = decoded
                .bytes
                .iter()
                .map(|byte| int_type.const_int(u64::from(*byte), false))
                .collect();
            Ok(int_type.const_array(&values).into())
        } else {
            let mut values = Vec::with_capacity(decoded.bytes.len() / decoded.unit_size as usize);
            for chunk in decoded.bytes.chunks(decoded.unit_size as usize) {
                let mut value: u64 = 0;
                for (index, byte) in chunk.iter().enumerate() {
                    value |= u64::from(*byte) << (8 * index);
                }
                values.push(int_type.const_int(value, false));
            }
            Ok(int_type.const_array(&values).into())
        }
    }

    fn gen_array_literal(
        &mut self,
        node: NodeId,
        literal_value: &crate::ast::ArrayLiteral,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let ty = self.type_of(node);
        let llvm_type = self.llvm_type(ty)?;
        let BasicTypeEnum::ArrayType(array_type) = llvm_type else {
            return Err("array literal must have an array type".to_string());
        };
        let element_type = array_type.get_element_type();
        let slot = self
            .builder
            .build_alloca(llvm_type, "array_literal")
            .map_err(|error| format!("cannot allocate array literal: {error}"))?;
        let element_type_id = match self.sema.types.get(ty).clone() {
            Type::Array { element, .. } => element,
            _ => return Err("array literal type mismatch".to_string()),
        };
        let mut position: u64 = 0;
        for element in &literal_value.elements {
            match element {
                ArrayElement::Value(expression) => {
                    let value = self.gen_expr(*expression)?;
                    let pointer = self.element_address(
                        slot,
                        element_type_id,
                        self.context.i64_type().const_int(position, false),
                    )?;
                    self.builder
                        .build_store(pointer, value)
                        .map_err(|error| format!("cannot store array element: {error}"))?;
                    position += 1;
                }
                ArrayElement::Repeat { value, count } => {
                    let repeated = self.gen_expr(*value)?;
                    let total = self.const_integer(*count)?;
                    for _ in 0..total.max(0) {
                        let pointer = self.element_address(
                            slot,
                            element_type_id,
                            self.context.i64_type().const_int(position, false),
                        )?;
                        self.builder
                            .build_store(pointer, repeated)
                            .map_err(|error| format!("cannot store array element: {error}"))?;
                        position += 1;
                    }
                }
                ArrayElement::Range(range) => {
                    let start = self.const_integer(range.start)?;
                    let end = self.const_integer(range.end)?;
                    let step = match range.step {
                        Some(step) => self.const_integer(step)?,
                        None => match range.direction {
                            crate::ast::RangeDirection::Ascending => 1,
                            crate::ast::RangeDirection::Descending => -1,
                            crate::ast::RangeDirection::Auto => {
                                if end >= start {
                                    1
                                } else {
                                    -1
                                }
                            }
                        },
                    };
                    let mut current = start;
                    loop {
                        let in_range = match range.direction {
                            crate::ast::RangeDirection::Ascending => {
                                current < end || (range.inclusive && current == end)
                            }
                            crate::ast::RangeDirection::Descending => {
                                current > end || (range.inclusive && current == end)
                            }
                            crate::ast::RangeDirection::Auto => {
                                if step > 0 {
                                    current < end || (range.inclusive && current == end)
                                } else {
                                    current > end || (range.inclusive && current == end)
                                }
                            }
                        };
                        if !in_range {
                            break;
                        }
                        let value = element_type.into_int_type().const_int(current as u64, true);
                        let pointer = self.element_address(
                            slot,
                            element_type_id,
                            self.context.i64_type().const_int(position, false),
                        )?;
                        self.builder
                            .build_store(pointer, value)
                            .map_err(|error| format!("cannot store array element: {error}"))?;
                        position += 1;
                        current += step;
                    }
                }
            }
        }
        self.builder
            .build_load(llvm_type, slot, "array")
            .map_err(|error| format!("cannot load array literal: {error}"))
    }

    fn const_integer(&mut self, node: NodeId) -> Result<i64, String> {
        match self.ast.node(node).kind.clone() {
            NodeKind::IntegerLiteral(literal_value) => literal::decode_integer(&literal_value.raw)
                .map(|value| value as i64)
                .map_err(|message| format!("invalid integer literal: {message}")),
            NodeKind::Unary(unary) if unary.op == UnaryOp::Negate => {
                Ok(-self.const_integer(unary.operand)?)
            }
            NodeKind::Binary(binary) => {
                let left = self.const_integer(binary.left)?;
                let right = self.const_integer(binary.right)?;
                Ok(match binary.op {
                    BinaryOp::Add => left.wrapping_add(right),
                    BinaryOp::Subtract => left.wrapping_sub(right),
                    BinaryOp::Multiply => left.wrapping_mul(right),
                    BinaryOp::Divide => left.wrapping_div(right),
                    BinaryOp::Remainder => left.wrapping_rem(right),
                    BinaryOp::ShiftLeft => left.wrapping_shl(right as u32),
                    BinaryOp::ShiftRight => left.wrapping_shr(right as u32),
                    _ => return Err("unsupported constant expression".to_string()),
                })
            }
            _ => Err("expected a constant integer".to_string()),
        }
    }

    fn gen_call_expr(
        &mut self,
        node: NodeId,
        call: &CallExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        match self.sema.resolutions[node as usize].clone() {
            Some(Resolution::Construct { .. })
            | Some(Resolution::ConstructVariant { .. })
            | Some(Resolution::ConstructUnion { .. }) => self.gen_construction(node),
            Some(Resolution::SizeOf { ty }) => {
                let size = self.sema.size_align(ty).0;
                let llvm_type = self.llvm_type(self.type_of(node))?.into_int_type();
                Ok(llvm_type.const_int(size, false).into())
            }
            Some(Resolution::EnvironmentFacts { host }) => {
                self.gen_environment_facts_value(node, host)
            }
            Some(Resolution::EnvironmentFactsQuery {
                base,
                architecture,
                expected,
            }) => {
                let base_value = self.gen_expr(base)?;
                let BasicValueEnum::StructValue(facts) = base_value else {
                    return Err("environment facts query requires a facts value".to_string());
                };
                let field = self
                    .builder
                    .build_extract_value(facts, u32::from(architecture), "facts_field")
                    .map_err(|error| format!("cannot read environment facts: {error}"))?;
                let expected = self
                    .context
                    .i32_type()
                    .const_int(u64::from(expected), false);
                let result = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        field.into_int_value(),
                        expected,
                        "facts_query",
                    )
                    .map_err(|error| format!("cannot compare environment facts: {error}"))?;
                let boolean = self
                    .builder
                    .build_int_z_extend(result, self.context.i8_type(), "facts_bool")
                    .map_err(|error| format!("cannot widen environment query: {error}"))?;
                Ok(boolean.into())
            }
            Some(Resolution::Function(index)) => {
                let function = *self
                    .functions
                    .get(&index)
                    .ok_or_else(|| "missing callee".to_string())?;
                let is_method = self.sema.functions[index as usize].method_of.is_some();
                let mut arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                    Vec::with_capacity(call.arguments.len() + usize::from(is_method));
                let mut receiver = None;
                let mut base_call = false;
                if is_method {
                    let Some(access) = self.callee_member_access(call.callee) else {
                        return Err("method call requires a receiver".to_string());
                    };
                    base_call = matches!(self.ast.node(access.base).kind, NodeKind::Base);
                    let receiver_pointer = self.gen_instance_pointer(access.base)?;
                    receiver = Some(receiver_pointer);
                    arguments.push(receiver_pointer.into());
                }
                let parameter_offset = usize::from(is_method);
                let parameters = self.sema.functions[index as usize].parameters.clone();
                let mapped = self.sema.call_arguments.get(&node).cloned();
                let count = mapped
                    .as_ref()
                    .map_or(call.arguments.len(), |mapped| mapped.len());
                for position in 0..count {
                    let value_node = match &mapped {
                        Some(mapped) => mapped[position],
                        None => call.arguments[position].value,
                    };
                    let by_ref = parameters
                        .get(parameter_offset + position)
                        .is_some_and(|parameter| parameter.by_ref);
                    if by_ref {
                        let address = self.gen_lvalue(value_node)?.ok_or_else(|| {
                            "by-reference argument is not addressable".to_string()
                        })?;
                        arguments.push(address.into());
                    } else {
                        arguments.push(self.gen_coerced_expr(value_node)?.into());
                    }
                }
                // Trailing arguments matched by the function's `wildcard` are
                // passed unchecked, using the platform default ABI (§3.6.3).
                if let Some(extras) = self.sema.wildcard_arguments.get(&node).cloned() {
                    for extra in extras {
                        arguments.push(self.gen_variadic_argument(extra)?.into());
                    }
                }
                let call_site = if let Some(receiver_pointer) = receiver {
                    let receiver_type = if is_method {
                        self.callee_member_access(call.callee)
                            .map_or(TypeId::ERROR, |access| self.type_of(access.base))
                    } else {
                        TypeId::ERROR
                    };
                    let interface_index = if base_call {
                        None
                    } else {
                        match self.sema.types.get(receiver_type) {
                            Type::Named(receiver_index)
                                if self.sema.type_defs[*receiver_index as usize].kind
                                    == TypeDefKind::Interface =>
                            {
                                Some(*receiver_index)
                            }
                            _ => None,
                        }
                    };
                    match interface_index {
                        Some(interface_index) => self.gen_interface_call(
                            receiver_pointer,
                            interface_index,
                            index,
                            &arguments,
                        )?,
                        None => {
                            let slot = if base_call {
                                None
                            } else {
                                self.vtable_slot(receiver_type, index)
                            };
                            match slot {
                                Some(slot) => {
                                    // Virtual dispatch: load the slot from the vtable in
                                    // the instance header (§3.7.1).
                                    let pointer_type =
                                        self.context.ptr_type(AddressSpace::default());
                                    let vtable = self
                                        .builder
                                        .build_load(pointer_type, receiver_pointer, "vtable")
                                        .map_err(|error| format!("cannot load vtable: {error}"))?
                                        .into_pointer_value();
                                    let slot_address = self.address_with_size(
                                        vtable,
                                        self.pointer_byte_offset(1),
                                        self.context.i64_type().const_int(slot as u64, false),
                                    )?;
                                    let callee_pointer = self
                                        .builder
                                        .build_load(pointer_type, slot_address, "vslot")
                                        .map_err(|error| {
                                            format!("cannot load vtable slot: {error}")
                                        })?
                                        .into_pointer_value();
                                    let signature = self.function_type(index)?;
                                    self.builder
                                        .build_indirect_call(
                                            signature,
                                            callee_pointer,
                                            &arguments,
                                            "virtual_call",
                                        )
                                        .map_err(|error| format!("cannot dispatch call: {error}"))?
                                }
                                None => self
                                    .builder
                                    .build_call(function, &arguments, "call")
                                    .map_err(|error| format!("cannot call function: {error}"))?,
                            }
                        }
                    }
                } else {
                    self.builder
                        .build_call(function, &arguments, "call")
                        .map_err(|error| format!("cannot call function: {error}"))?
                };
                if let Some(convention) = self.sema.functions[index as usize].calling_convention {
                    if let Some(cc) = llvm_calling_convention(convention) {
                        call_site.set_call_convention(cc);
                    }
                }
                match self.sema.functions[index as usize].return_type {
                    Some(_) => match call_site.try_as_basic_value() {
                        ValueKind::Basic(value) => Ok(value),
                        ValueKind::Instruction(_) => {
                            Err("call did not produce a value".to_string())
                        }
                    },
                    None => Ok(self.context.i8_type().const_zero().into()),
                }
            }
            Some(Resolution::CompileTimeNoOp) => Ok(self.context.i8_type().const_zero().into()),
            Some(Resolution::Constant { ty, value }) => {
                let llvm_type = self.llvm_type(ty)?.into_int_type();
                Ok(llvm_type.const_int(value as u64, false).into())
            }
            Some(Resolution::TopLevelConstant { .. }) => {
                Err("compile-time variable is not callable".to_string())
            }
            _ => {
                // Indirect call through a function value (§3.6.3, §4.5).
                let callee_type = self.type_of(call.callee);
                let Type::Function {
                    parameters,
                    wildcard,
                    return_type,
                    calling_convention,
                    ..
                } = self.sema.types.get(callee_type).clone()
                else {
                    return Err("call target is not callable".to_string());
                };
                let closure = self.gen_expr(call.callee)?.into_pointer_value();
                let (code, environment) = self.load_closure(closure)?;
                let pointer_type = self.context.ptr_type(AddressSpace::default());
                let mut llvm_parameters = Vec::with_capacity(parameters.len() + 1);
                llvm_parameters.push(pointer_type.into());
                for parameter in &parameters {
                    llvm_parameters.push(self.llvm_type(*parameter)?.into());
                }
                let function_type = match return_type {
                    Some(ty) => self.llvm_type(ty)?.fn_type(&llvm_parameters, wildcard),
                    None => self.context.void_type().fn_type(&llvm_parameters, wildcard),
                };
                let mut arguments = Vec::with_capacity(call.arguments.len() + 1);
                arguments.push(environment.into());
                let mapped = self.sema.call_arguments.get(&node).cloned();
                let count = mapped
                    .as_ref()
                    .map_or(call.arguments.len(), |mapped| mapped.len());
                for position in 0..count {
                    let value_node = match &mapped {
                        Some(mapped) => mapped[position],
                        None => call.arguments[position].value,
                    };
                    arguments.push(self.gen_coerced_expr(value_node)?.into());
                }
                let call_site = self
                    .builder
                    .build_indirect_call(function_type, code, &arguments, "indirect")
                    .map_err(|error| format!("cannot call function value: {error}"))?;
                if let Some(convention) = calling_convention {
                    if let Some(cc) = llvm_calling_convention(convention) {
                        call_site.set_call_convention(cc);
                    }
                }
                match return_type {
                    Some(_) => match call_site.try_as_basic_value() {
                        ValueKind::Basic(value) => Ok(value),
                        ValueKind::Instruction(_) => {
                            Err("function value did not produce a value".to_string())
                        }
                    },
                    None => Ok(self.context.i8_type().const_zero().into()),
                }
            }
        }
    }

    /// Invokes a method or accessor on a receiver, choosing interface, virtual
    /// or direct dispatch based on the static receiver type.
    fn gen_method_dispatch(
        &mut self,
        method: u32,
        receiver_type: TypeId,
        receiver: PointerValue<'ctx>,
        extra_arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>>,
    ) -> Result<CallSiteValue<'ctx>, String> {
        let mut arguments: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            Vec::with_capacity(extra_arguments.len() + 1);
        arguments.push(receiver.into());
        arguments.extend(extra_arguments);
        if let Type::Named(index) = self.sema.types.get(receiver_type).clone() {
            if self.sema.type_defs[index as usize].kind == TypeDefKind::Interface {
                return self.gen_interface_call(receiver, index, method, &arguments);
            }
            if self.sema.type_defs[index as usize].kind == TypeDefKind::Class {
                if let Some(slot) = self.vtable_slot(receiver_type, method) {
                    let pointer_type = self.context.ptr_type(AddressSpace::default());
                    let vtable = self
                        .builder
                        .build_load(pointer_type, receiver, "vtable")
                        .map_err(|error| format!("cannot load vtable: {error}"))?
                        .into_pointer_value();
                    let slot_address = self.address_with_size(
                        vtable,
                        self.pointer_byte_offset(1),
                        self.context.i64_type().const_int(slot as u64, false),
                    )?;
                    let callee = self
                        .builder
                        .build_load(pointer_type, slot_address, "vslot")
                        .map_err(|error| format!("cannot load vtable slot: {error}"))?
                        .into_pointer_value();
                    let signature = self.function_type(method)?;
                    return self
                        .builder
                        .build_indirect_call(signature, callee, &arguments, "virtual_call")
                        .map_err(|error| format!("cannot dispatch call: {error}"));
                }
            }
        }
        let function = *self
            .functions
            .get(&method)
            .ok_or_else(|| "missing method".to_string())?;
        self.builder
            .build_call(function, &arguments, "method_call")
            .map_err(|error| format!("cannot call method: {error}"))
    }

    /// Address of the instance a call or field access operates on.
    fn gen_instance_pointer(&mut self, node: NodeId) -> Result<PointerValue<'ctx>, String> {
        if matches!(self.ast.node(node).kind, NodeKind::This | NodeKind::Base) {
            let slot = self
                .current_this_slot
                .ok_or_else(|| "no this slot".to_string())?;
            let pointer_type = self.context.ptr_type(AddressSpace::default());
            let pointer = self
                .builder
                .build_load(pointer_type, slot, "this")
                .map_err(|error| format!("cannot load this: {error}"))?;
            return Ok(pointer.into_pointer_value());
        }
        let ty = self.type_of(node);
        if matches!(
            self.sema.types.get(ty),
            Type::Named(index) if matches!(
                self.sema.type_defs[*index as usize].kind,
                TypeDefKind::Class | TypeDefKind::Interface
            )
        ) {
            return Ok(self.gen_expr(node)?.into_pointer_value());
        }
        match self.gen_lvalue(node)? {
            Some(pointer) => Ok(pointer),
            None => {
                let value = self.gen_expr(node)?;
                let llvm_type = self.llvm_type(ty)?;
                let slot = self
                    .builder
                    .build_alloca(llvm_type, "receiver")
                    .map_err(|error| format!("cannot allocate receiver: {error}"))?;
                self.builder
                    .build_store(slot, value)
                    .map_err(|error| format!("cannot store receiver: {error}"))?;
                Ok(slot)
            }
        }
    }

    // -- construction ------------------------------------------------------

    fn instance_llvm_type(&mut self, ty: TypeId) -> Result<BasicTypeEnum<'ctx>, String> {
        match self.sema.types.get(ty).clone() {
            Type::Named(index) => {
                let definition = &self.sema.type_defs[index as usize];
                match definition.kind {
                    TypeDefKind::Structure | TypeDefKind::Class => {
                        let struct_type = self.struct_type(index)?;
                        Ok(struct_type.into())
                    }
                    TypeDefKind::Variant | TypeDefKind::Union => {
                        let size = u32::try_from(definition.instance_size)
                            .map_err(|_| "instance is too large".to_string())?;
                        Ok(self.context.i8_type().array_type(size.max(1)).into())
                    }
                    _ => Err("this type has no instance layout".to_string()),
                }
            }
            _ => Err("this type has no instance layout".to_string()),
        }
    }

    fn instance_size(&self, ty: TypeId) -> u64 {
        match self.sema.types.get(ty) {
            Type::Named(index) => self.sema.type_defs[*index as usize].instance_size,
            _ => self.sema.size_align(ty).0,
        }
    }

    fn gen_this_value(&mut self) -> Result<BasicValueEnum<'ctx>, String> {
        let slot = self
            .current_this_slot
            .ok_or_else(|| "no this slot".to_string())?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let pointer = self
            .builder
            .build_load(pointer_type, slot, "this")
            .map_err(|error| format!("cannot load this: {error}"))?
            .into_pointer_value();
        let owner = self.sema.functions[self.current_function as usize]
            .method_of
            .ok_or_else(|| "this outside a method".to_string())?;
        match self.sema.types.get(owner).clone() {
            Type::Named(index)
                if self.sema.type_defs[index as usize].kind == TypeDefKind::Class =>
            {
                Ok(pointer.into())
            }
            _ => {
                let instance_type = self.instance_llvm_type(owner)?;
                self.builder
                    .build_load(instance_type, pointer, "this_value")
                    .map_err(|error| format!("cannot load this: {error}"))
            }
        }
    }

    /// Whether `ty` has a `Construct`/`Destruct` method with compile-time-only
    /// side effects (§11.4/§11.8).
    fn type_has_compile_time_side_effects(&self, ty: TypeId, method: &str) -> bool {
        let Type::Named(index) = self.sema.types.get(ty) else {
            return false;
        };
        let Some(methods) = self.sema.type_defs[*index as usize].methods.get(method) else {
            return false;
        };
        methods.iter().any(|function| {
            self.sema
                .compile_time_side_effect_functions
                .contains(function)
        })
    }

    /// Constructs a value of the node's type into `storage` (§4.6).
    fn gen_construct_into(
        &mut self,
        node: NodeId,
        storage: PointerValue<'ctx>,
    ) -> Result<(), String> {
        let Some(Resolution::Construct { type_id, method }) =
            self.sema.resolutions[node as usize].clone()
        else {
            return Err("expected a construction expression".to_string());
        };
        if self.type_has_compile_time_side_effects(type_id, "Construct") {
            return Err(
                "cannot construct this type at runtime: its constructor writes outer compile-time variables (§11.4/§11.8)"
                    .to_string(),
            );
        }
        let Type::Named(index) = self.sema.types.get(type_id).clone() else {
            return Err("construction requires a named type".to_string());
        };
        let fields = self.sema.type_defs[index as usize].fields.clone();
        let initializers = self.sema.type_defs[index as usize]
            .field_initializers
            .clone();
        for (position, initializer) in initializers.iter().enumerate() {
            let Some(expression) = initializer else {
                continue;
            };
            let value = self.gen_expr(*expression)?;
            let pointer = self
                .struct_field_pointer(storage, type_id, position as u32)?
                .ok_or_else(|| "missing field pointer".to_string())?;
            self.builder
                .build_store(pointer, value)
                .map_err(|error| format!("cannot initialize field: {error}"))?;
        }
        let _ = fields;
        if method.is_none() {
            // Built-in exceptions default InnerError to Optional.Null and
            // accept an explicit inner exception at construction (§15.2).
            if crate::sema::BUILTIN_EXCEPTION_NAMES
                .contains(&self.sema.type_defs[index as usize].name.as_str())
                && !self.sema.type_defs[index as usize].fields.is_empty()
            {
                let pointer = self
                    .struct_field_pointer(storage, type_id, 0)?
                    .ok_or_else(|| "missing InnerError field".to_string())?;
                match self.sema.call_arguments.get(&node).cloned() {
                    Some(mapped) if !mapped.is_empty() => {
                        let value = self.gen_coerced_expr(mapped[0])?;
                        self.builder.build_store(pointer, value).map_err(|error| {
                            format!("cannot initialize InnerError: {error}")
                        })?;
                    }
                    _ => {
                        // Optional.Null tag byte.
                        let tag =
                            self.builder
                                .build_load(self.context.i8_type(), pointer, "inner_tag");
                        let _ = tag;
                        self.builder
                            .build_store(pointer, self.context.i8_type().const_int(1, false))
                            .map_err(|error| {
                                format!("cannot initialize InnerError: {error}")
                            })?;
                    }
                }
            }
        }
        if let Some(method) = method {
            let function = *self
                .functions
                .get(&method)
                .ok_or_else(|| "missing constructor".to_string())?;
            let mut arguments = Vec::new();
            arguments.push(storage.into());
            let mapped = self.sema.call_arguments.get(&node).cloned();
            match mapped {
                Some(mapped) => {
                    for value_node in mapped {
                        arguments.push(self.gen_coerced_expr(value_node)?.into());
                    }
                }
                None => {
                    if let NodeKind::Call(call) = self.ast.node(node).kind.clone() {
                        for argument in &call.arguments {
                            arguments.push(self.gen_expr(argument.value)?.into());
                        }
                    }
                }
            }
            self.builder
                .build_call(function, &arguments, "construct")
                .map_err(|error| format!("cannot call constructor: {error}"))?;
        }
        Ok(())
    }

    fn gen_variant_state_value(
        &mut self,
        type_id: TypeId,
        state: u32,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let instance_type = self.instance_llvm_type(type_id)?;
        let storage = self
            .builder
            .build_alloca(instance_type, "variant_state")
            .map_err(|error| format!("cannot allocate variant: {error}"))?;
        self.builder
            .build_store(storage, instance_type.const_zero())
            .map_err(|error| format!("cannot initialize variant: {error}"))?;
        self.gen_variant_into(storage, type_id, state, None)?;
        self.builder
            .build_load(instance_type, storage, "variant_value")
            .map_err(|error| format!("cannot load variant: {error}"))
    }

    fn gen_variant_into(
        &mut self,
        storage: PointerValue<'ctx>,
        type_id: TypeId,
        state: u32,
        payload: Option<BasicValueEnum<'ctx>>,
    ) -> Result<(), String> {
        let Type::Named(index) = self.sema.types.get(type_id).clone() else {
            return Err("variant construction requires a variant".to_string());
        };
        let (tag_type, payload_offset) = {
            let definition = &self.sema.type_defs[index as usize];
            (
                definition
                    .tag_type
                    .ok_or_else(|| "variant has no tag type".to_string())?,
                definition.payload_offset,
            )
        };
        let tag_llvm = self.llvm_type(tag_type)?.into_int_type();
        let tag_address =
            self.address_with_size(storage, 1, self.context.i64_type().const_zero())?;
        self.builder
            .build_store(tag_address, tag_llvm.const_int(u64::from(state), false))
            .map_err(|error| format!("cannot store variant tag: {error}"))?;
        if let Some(payload) = payload {
            let payload_address = self.address_with_size(
                storage,
                1,
                self.context.i64_type().const_int(payload_offset, false),
            )?;
            self.builder
                .build_store(payload_address, payload)
                .map_err(|error| format!("cannot store variant payload: {error}"))?;
        }
        Ok(())
    }

    /// Lowers a member construction (`Variant.State(value)` / `Union.Member(value)`).
    fn gen_member_construction_into(
        &mut self,
        node: NodeId,
        storage: PointerValue<'ctx>,
    ) -> Result<(), String> {
        let argument = match self.ast.node(node).kind.clone() {
            NodeKind::Call(call) => call
                .arguments
                .first()
                .map(|argument| argument.value)
                .ok_or_else(|| "member construction requires a value".to_string())?,
            _ => return Err("expected a member construction".to_string()),
        };
        match self.sema.resolutions[node as usize].clone() {
            Some(Resolution::ConstructVariant { type_id, state }) => {
                let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                    return Err("variant construction requires a variant".to_string());
                };
                let payload_type = self.sema.type_defs[index as usize]
                    .variant_states
                    .get(state as usize)
                    .and_then(|state| state.payload);
                let payload = match payload_type {
                    Some(_) => Some(self.gen_expr(argument)?),
                    None => None,
                };
                self.gen_variant_into(storage, type_id, state, payload)
            }
            Some(Resolution::ConstructUnion { type_id, member }) => {
                let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                    return Err("union construction requires a union".to_string());
                };
                let (offset, member_type) = {
                    let entry = self.sema.type_defs[index as usize]
                        .union_members
                        .get(member as usize)
                        .ok_or_else(|| "missing union member".to_string())?;
                    (entry.offset, entry.ty)
                };
                let value = self.gen_expr(argument)?;
                let address = self.address_with_size(
                    storage,
                    1,
                    self.context.i64_type().const_int(offset, false),
                )?;
                let _ = member_type;
                self.builder
                    .build_store(address, value)
                    .map_err(|error| format!("cannot store union member: {error}"))?;
                Ok(())
            }
            _ => Err("expected a member construction".to_string()),
        }
    }

    fn gen_construction(&mut self, node: NodeId) -> Result<BasicValueEnum<'ctx>, String> {
        let resolution = self.sema.resolutions[node as usize].clone();
        let (type_id, kind) = match resolution.clone() {
            Some(Resolution::Construct { type_id, .. }) => {
                let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                    return Err("construction requires a named type".to_string());
                };
                (type_id, self.sema.type_defs[index as usize].kind)
            }
            Some(Resolution::ConstructVariant { type_id, .. })
            | Some(Resolution::ConstructUnion { type_id, .. }) => {
                let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                    return Err("construction requires a named type".to_string());
                };
                (type_id, self.sema.type_defs[index as usize].kind)
            }
            _ => return Err("expected a construction expression".to_string()),
        };
        let Type::Named(_index) = self.sema.types.get(type_id).clone() else {
            return Err("construction requires a named type".to_string());
        };
        if matches!(kind, TypeDefKind::Variant | TypeDefKind::Union) {
            let instance_type = self.instance_llvm_type(type_id)?;
            let storage = self
                .builder
                .build_alloca(instance_type, "member_construction")
                .map_err(|error| format!("cannot allocate value: {error}"))?;
            self.builder
                .build_store(storage, instance_type.const_zero())
                .map_err(|error| format!("cannot initialize value: {error}"))?;
            self.gen_member_construction_into(node, storage)?;
            return self
                .builder
                .build_load(instance_type, storage, "member_value")
                .map_err(|error| format!("cannot load value: {error}"));
        }
        let is_class = kind == TypeDefKind::Class;
        let instance_type = self.instance_llvm_type(type_id)?;
        let storage = self
            .builder
            .build_alloca(instance_type, "constructed")
            .map_err(|error| format!("cannot allocate instance: {error}"))?;
        self.builder
            .build_store(storage, instance_type.const_zero())
            .map_err(|error| format!("cannot initialize instance: {error}"))?;
        self.emit_instance_header(type_id, storage)?;
        self.gen_construct_into(node, storage)?;
        if is_class {
            Ok(storage.into())
        } else {
            self.builder
                .build_load(instance_type, storage, "constructed_value")
                .map_err(|error| format!("cannot load constructed value: {error}"))
        }
    }

    fn gen_cast_expr(
        &mut self,
        node: NodeId,
        cast: &CastExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if let Some(Resolution::Conversion { method }) =
            self.sema.resolutions[node as usize].clone()
        {
            let value = self.gen_expr(cast.value)?;
            return self.gen_operator_call(method, vec![value]);
        }
        self.gen_cast_expr_impl(node, cast)
    }

    fn gen_cast_expr_impl(
        &mut self,
        node: NodeId,
        cast: &CastExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let source_type = self.type_of(cast.value);
        let target_type = self.type_of(node);
        // An array converts to a pointer to its first element without copying
        // (§3.6.1), so the address of the array itself is the conversion result.
        if matches!(self.sema.types.get(source_type), Type::Array { .. })
            && matches!(self.sema.types.get(target_type), Type::Pointer { .. })
        {
            if let Some(address) = self.gen_lvalue(cast.value)? {
                return Ok(address.into());
            }
        }
        let value = self.gen_expr(cast.value)?;
        self.convert(value, source_type, target_type)
    }

    /// Builds a BID special value (NaN/Infinity) as an integer constant.
    fn decimal_special_constant(
        &mut self,
        bytes: u8,
        infinite: bool,
        negative: bool,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let int_type = match bytes {
            4 => self.context.i32_type(),
            8 => self.context.i64_type(),
            _ => self.context.i128_type(),
        };
        let mut high: u64 = if infinite {
            0x7800_0000_0000_0000
        } else {
            0x7c00_0000_0000_0000
        };
        if negative {
            high |= 0x8000_0000_0000_0000;
        }
        let value = match bytes {
            4 => int_type.const_int(high >> 32, false),
            8 => int_type.const_int(high, false),
            _ => {
                let shift = int_type.const_int(64, false);
                int_type.const_int(high, false).const_shl(shift)
            }
        };
        Ok(value.into())
    }

    #[allow(unsafe_code)]
    /// Converts a binary float to a correctly rounded BID decimal by asking
    /// libc for the correctly rounded decimal string at the target precision
    /// and accumulating its digits with BID arithmetic (Draft 1.1732 §3.2).
    fn convert_float_to_decimal(
        &mut self,
        value: BasicValueEnum<'ctx>,
        _from: u8,
        to: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let f64_type = self.context.f64_type();
        let i64_type = self.context.i64_type();
        let i8_type = self.context.i8_type();
        let i32_type = self.context.i32_type();
        let source = value.into_float_value();
        let source = if source.get_type() == f64_type {
            source
        } else {
            self.builder
                .build_float_ext(source, f64_type, "float_to_decimal64")
                .map_err(|error| format!("cannot widen float: {error}"))?
        };
        // Split sign and magnitude through the bit pattern so negative zero is
        // preserved and NaN/Infinity signs can be reconstructed.
        let bits = self
            .builder
            .build_bit_cast(source, i64_type, "decimal_float_bits")
            .map_err(|error| format!("cannot inspect float: {error}"))?
            .into_int_value();
        let sign_mask = i64_type.const_int(0x8000_0000_0000_0000, false);
        let sign_bits = self
            .builder
            .build_and(bits, sign_mask, "decimal_sign_bits")
            .map_err(|error| format!("cannot inspect sign: {error}"))?;
        let negative = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                sign_bits,
                i64_type.const_zero(),
                "decimal_negative",
            )
            .map_err(|error| format!("cannot test sign: {error}"))?;
        let magnitude_bits = self
            .builder
            .build_and(
                bits,
                i64_type.const_int(0x7fff_ffff_ffff_ffff, false),
                "decimal_magnitude_bits",
            )
            .map_err(|error| format!("cannot clear sign: {error}"))?;
        let magnitude = self
            .builder
            .build_bit_cast(magnitude_bits, f64_type, "decimal_magnitude")
            .map_err(|error| format!("cannot reconstruct float: {error}"))?
            .into_float_value();
        let zero = f64_type.const_zero();
        let is_nan = self
            .builder
            .build_float_compare(FloatPredicate::UNO, source, source, "decimal_nan")
            .map_err(|error| format!("cannot test float: {error}"))?;
        let is_inf = self
            .builder
            .build_float_compare(
                FloatPredicate::OEQ,
                magnitude,
                f64_type.const_float(f64::INFINITY),
                "decimal_inf",
            )
            .map_err(|error| format!("cannot test infinity: {error}"))?;
        let special = self
            .builder
            .build_or(is_nan, is_inf, "decimal_special")
            .map_err(|error| format!("cannot combine tests: {error}"))?;
        let safe = self
            .builder
            .build_select(special, zero, magnitude, "decimal_safe")
            .map_err(|error| format!("cannot select float: {error}"))?
            .into_float_value();

        // `%.*e` with precision = significant digits - 1 is correctly rounded
        // by glibc; accumulate the digits with BID arithmetic so coefficients
        // larger than i64/i128 field limits are represented exactly.
        let digits: u64 = match to {
            4 => 7,
            8 => 16,
            _ => 34,
        };
        let format = match to {
            4 => "%.6e",
            8 => "%.15e",
            _ => "%.33e",
        };
        let buffer = self
            .builder
            .build_alloca(i8_type.array_type(64), "decimal_buffer")
            .map_err(|error| format!("cannot allocate decimal buffer: {error}"))?;
        let i8_ptr = self.context.ptr_type(AddressSpace::default());
        let buffer_ptr = self
            .builder
            .build_pointer_cast(buffer, i8_ptr, "decimal_buffer_ptr")
            .map_err(|error| format!("cannot cast decimal buffer: {error}"))?;
        let format_ptr = self
            .builder
            .build_global_string_ptr(format, "decimal_format")
            .map_err(|error| format!("cannot create decimal format: {error}"))?;
        let pointer_bits = u32::from(self.sema.types.pointer_size()) * 8;
        let size_type = self
            .context
            .custom_width_int_type(
                std::num::NonZeroU32::new(pointer_bits)
                    .ok_or_else(|| "decimal size type width is zero".to_string())?,
            )
            .map_err(|error| format!("cannot create size type: {error}"))?;
        let snprintf_type =
            i32_type.fn_type(&[i8_ptr.into(), size_type.into(), i8_ptr.into()], true);
        let snprintf = self
            .module
            .get_function("snprintf")
            .unwrap_or_else(|| self.module.add_function("snprintf", snprintf_type, None));
        let buffer_size = size_type.const_int(64, false);
        self.builder
            .build_call(
                snprintf,
                &[
                    buffer_ptr.into(),
                    buffer_size.into(),
                    format_ptr.as_pointer_value().into(),
                    safe.into(),
                ],
                "decimal_format_call",
            )
            .map_err(|error| format!("cannot format decimal: {error}"))?;

        let zero_bid = self.gen_decimal_integer_literal(to, 0)?;
        let ten_bid = self.gen_decimal_integer_literal(to, 10)?;
        let mut result = zero_bid;
        for index in 0..digits {
            // The string is `d.ddd...e±xx`: skip the decimal point at 1.
            let position = if index == 0 { 0 } else { index + 1 };
            let position_value = i64_type.const_int(position, false);
            let pointer = unsafe {
                self.builder
                    .build_gep(i8_type, buffer_ptr, &[position_value], "decimal_digit_ptr")
                    .map_err(|error| format!("cannot address decimal digit: {error}"))?
            };
            let character = self
                .builder
                .build_load(i8_type, pointer, "decimal_digit")
                .map_err(|error| format!("cannot load decimal digit: {error}"))?
                .into_int_value();
            let digit = self
                .builder
                .build_int_sub(
                    character,
                    i8_type.const_int(u64::from(b'0'), false),
                    "decimal_digit_value",
                )
                .map_err(|error| format!("cannot decode decimal digit: {error}"))?;
            let digit = self
                .builder
                .build_int_z_extend(digit, i64_type, "decimal_digit64")
                .map_err(|error| format!("cannot widen decimal digit: {error}"))?;
            let digit_bid = self.gen_decimal_integer_from_value(to, digit)?;
            result = self.gen_decimal_binary(BinaryOp::Multiply, result, ten_bid, to)?;
            result = self.gen_decimal_binary(BinaryOp::Add, result, digit_bid, to)?;
        }

        // The decimal exponent follows `e`, starting at offset digits + 1; the
        // sign is at offset digits + 2. strtol handles `+`/`-` and the digits.
        let exponent_position = i64_type.const_int(digits + 2, false);
        let exponent_pointer = unsafe {
            self.builder
                .build_gep(
                    i8_type,
                    buffer_ptr,
                    &[exponent_position],
                    "decimal_exponent_ptr",
                )
                .map_err(|error| format!("cannot address decimal exponent: {error}"))?
        };
        let strtol_type = i64_type.fn_type(&[i8_ptr.into(), i8_ptr.into(), i32_type.into()], false);
        let strtol = self
            .module
            .get_function("strtol")
            .unwrap_or_else(|| self.module.add_function("strtol", strtol_type, None));
        let exponent = self
            .builder
            .build_call(
                strtol,
                &[
                    exponent_pointer.into(),
                    i8_ptr.const_null().into(),
                    i32_type.const_int(10, false).into(),
                ],
                "decimal_exponent",
            )
            .map_err(|error| format!("cannot parse decimal exponent: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal exponent produced no value".to_string())?
            .into_int_value();
        // The string has `digits` significant digits: coefficient C represents
        // C * 10^(exponent - (digits - 1)).
        let scale = self
            .builder
            .build_int_sub(
                exponent,
                i64_type.const_int(digits - 1, false),
                "decimal_scale",
            )
            .map_err(|error| format!("cannot compute decimal scale: {error}"))?;
        let zero_i64 = i64_type.const_zero();
        let negative_scale = self
            .builder
            .build_int_compare(IntPredicate::SLT, scale, zero_i64, "decimal_scale_negative")
            .map_err(|error| format!("cannot test decimal scale: {error}"))?;
        let negated_scale = self
            .builder
            .build_int_sub(zero_i64, scale, "decimal_scale_abs")
            .map_err(|error| format!("cannot negate decimal scale: {error}"))?;
        let division_count = self
            .builder
            .build_select(negative_scale, negated_scale, zero_i64, "decimal_divisions")
            .map_err(|error| format!("cannot select decimal divisions: {error}"))?
            .into_int_value();
        let multiplication_count = self
            .builder
            .build_select(negative_scale, zero_i64, scale, "decimal_multiplications")
            .map_err(|error| format!("cannot select decimal multiplications: {error}"))?
            .into_int_value();
        result = self.gen_decimal_repeat(
            result,
            division_count,
            BinaryOp::Divide,
            ten_bid,
            to,
            "decimal_div_loop",
        )?;
        result = self.gen_decimal_repeat(
            result,
            multiplication_count,
            BinaryOp::Multiply,
            ten_bid,
            to,
            "decimal_mul_loop",
        )?;
        result = self.gen_decimal_negate_conditional(result, negative, to)?;
        let nan_value = self.decimal_special_constant(to, false, false)?;
        let inf_value = self.decimal_special_constant(to, true, false)?;
        let inf_value = self.gen_decimal_negate_conditional(inf_value, negative, to)?;
        let special_value = self
            .builder
            .build_select(is_nan, nan_value, inf_value, "decimal_special_value")
            .map_err(|error| format!("cannot select special decimal: {error}"))?;
        self.builder
            .build_select(special, special_value, result, "decimal_converted")
            .map_err(|error| format!("cannot select decimal: {error}"))
    }

    /// Repeats a BID multiply or divide by a constant `count` times.
    fn gen_decimal_repeat(
        &mut self,
        initial: BasicValueEnum<'ctx>,
        count: IntValue<'ctx>,
        op: BinaryOp,
        factor: BasicValueEnum<'ctx>,
        bytes: u8,
        name: &str,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let function = self.current_llvm_function()?;
        let i64_type = self.context.i64_type();
        let int_type = match bytes {
            4 => self.context.i32_type(),
            8 => self.context.i64_type(),
            _ => self.context.i128_type(),
        };
        let preheader = self
            .builder
            .get_insert_block()
            .ok_or_else(|| "decimal loop has no insertion block".to_string())?;
        let condition_block = self
            .context
            .append_basic_block(function, &format!("{name}_condition"));
        let body_block = self
            .context
            .append_basic_block(function, &format!("{name}_body"));
        let exit_block = self
            .context
            .append_basic_block(function, &format!("{name}_exit"));
        self.builder
            .build_unconditional_branch(condition_block)
            .map_err(|error| format!("cannot enter decimal loop: {error}"))?;
        self.builder.position_at_end(condition_block);
        let index = self
            .builder
            .build_phi(i64_type, &format!("{name}_index"))
            .map_err(|error| format!("cannot create loop index: {error}"))?;
        let value = self
            .builder
            .build_phi(int_type, &format!("{name}_value"))
            .map_err(|error| format!("cannot create loop value: {error}"))?;
        index.add_incoming(&[(&i64_type.const_zero(), preheader)]);
        value.add_incoming(&[(&initial, preheader)]);
        let done = self
            .builder
            .build_int_compare(
                IntPredicate::UGE,
                index.as_basic_value().into_int_value(),
                count,
                &format!("{name}_done"),
            )
            .map_err(|error| format!("cannot test decimal loop: {error}"))?;
        self.builder
            .build_conditional_branch(done, exit_block, body_block)
            .map_err(|error| format!("cannot branch decimal loop: {error}"))?;
        self.builder.position_at_end(body_block);
        let next_index = self
            .builder
            .build_int_add(
                index.as_basic_value().into_int_value(),
                i64_type.const_int(1, false),
                &format!("{name}_next_index"),
            )
            .map_err(|error| format!("cannot increment decimal loop: {error}"))?;
        let next_value = self.gen_decimal_binary(op, value.as_basic_value(), factor, bytes)?;
        self.builder
            .build_unconditional_branch(condition_block)
            .map_err(|error| format!("cannot continue decimal loop: {error}"))?;
        index.add_incoming(&[(&next_index, body_block)]);
        value.add_incoming(&[(&next_value, body_block)]);
        self.builder.position_at_end(exit_block);
        Ok(value.as_basic_value())
    }

    /// Applies decimal negation only when `condition` is true.
    fn gen_decimal_negate_conditional(
        &mut self,
        value: BasicValueEnum<'ctx>,
        condition: IntValue<'ctx>,
        bytes: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let negated = self.gen_decimal_negate(bytes, value)?;
        self.builder
            .build_select(condition, negated, value, "decimal_signed")
            .map_err(|error| format!("cannot select decimal sign: {error}"))
    }

    /// Converts between decimal widths with libgcc BID conversion helpers.
    fn convert_decimal_width(
        &mut self,
        value: BasicValueEnum<'ctx>,
        from: u8,
        to: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if from == to {
            return Ok(value);
        }
        let name = match (from, to) {
            (4, 8) => "__bid32_to_bid64",
            (4, 16) => "__bid32_to_bid128",
            (8, 4) => "__bid64_to_bid32",
            (8, 16) => "__bid64_to_bid128",
            (16, 4) => "__bid128_to_bid32",
            (16, 8) => "__bid128_to_bid64",
            _ => return Err("unsupported decimal width conversion".to_string()),
        };
        let source_type: BasicTypeEnum<'ctx> = match from {
            4 => self.context.i32_type().into(),
            8 => self.context.i64_type().into(),
            _ => self.context.i128_type().into(),
        };
        let target_type: BasicTypeEnum<'ctx> = match to {
            4 => self.context.i32_type().into(),
            8 => self.context.i64_type().into(),
            _ => self.context.i128_type().into(),
        };
        let function = self.bid_function(name, &[source_type], target_type)?;
        self.builder
            .build_call(function, &[value.into()], "decimal_cast")
            .map_err(|error| format!("cannot convert decimal width: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal width conversion produced no value".to_string())
    }

    /// Converts decimal to integer via BID rounding-to-nearest conversion.
    fn convert_decimal_to_integer(
        &mut self,
        value: BasicValueEnum<'ctx>,
        from: u8,
        signed: bool,
        to: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let (value, width) = if from == 4 {
            let widened = self.convert_decimal_width(value, 4, 8)?;
            (widened.into_int_value(), 8)
        } else {
            (value.into_int_value(), from)
        };
        let suffix = if signed { "int" } else { "uint" };
        let bits = u32::from(to) * 8;
        let function_name = if width == 8 {
            format!("__bid64_to_{suffix}{bits}_rnint")
        } else {
            format!("__bid128_to_{suffix}{bits}_rnint")
        };
        let input: BasicTypeEnum<'ctx> = if width == 8 {
            self.context.i64_type().into()
        } else {
            self.context.i128_type().into()
        };
        let output: BasicTypeEnum<'ctx> = if bits <= 32 {
            self.context.i32_type().into()
        } else {
            self.context.i64_type().into()
        };
        let function = self.bid_function(&function_name, &[input], output)?;
        let converted = self
            .builder
            .build_call(function, &[value.into()], "decimal_to_int")
            .map_err(|error| format!("cannot convert decimal: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal conversion produced no value".to_string())?
            .into_int_value();
        let target_type = self.int_type(to);
        if bits == 32 && to < 4 {
            Ok(self
                .builder
                .build_int_truncate(converted, target_type, "decimal_int")
                .map_err(|error| format!("cannot narrow integer: {error}"))?
                .into())
        } else {
            Ok(converted.into())
        }
    }

    /// Converts a runtime i64 coefficient to a BID decimal.
    fn gen_decimal_integer_from_value(
        &mut self,
        bytes: u8,
        value: IntValue<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let wide = if value.get_type().get_bit_width() < 64 {
            self.builder
                .build_int_s_extend(value, self.context.i64_type(), "decimal_i64")
                .map_err(|error| format!("cannot widen coefficient: {error}"))?
        } else if value.get_type().get_bit_width() > 64 {
            self.builder
                .build_int_truncate(value, self.context.i64_type(), "decimal_i64")
                .map_err(|error| format!("cannot narrow coefficient: {error}"))?
        } else {
            value
        };
        let function = self.bid_function(
            "__bid64_from_int64",
            &[self.context.i64_type().into()],
            self.context.i64_type().into(),
        )?;
        let converted = self
            .builder
            .build_call(function, &[wide.into()], "decimal_coefficient")
            .map_err(|error| format!("cannot convert coefficient: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "coefficient conversion produced no value".to_string())?;
        match bytes {
            8 => Ok(converted),
            4 => self.convert_decimal_width(converted, 8, 4),
            _ => self.convert_decimal_width(converted, 8, 16),
        }
    }

    /// Converts an integer value to a BID decimal of the requested width.
    fn convert_integer_to_decimal(
        &mut self,
        value: BasicValueEnum<'ctx>,
        signed: bool,
        to: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let from = value.into_int_value();
        let bits = from.get_type().get_bit_width();
        let wide = if bits < 64 {
            if signed {
                self.builder
                    .build_int_s_extend(from, self.context.i64_type(), "decimal_int64")
            } else {
                self.builder
                    .build_int_z_extend(from, self.context.i64_type(), "decimal_uint64")
            }
            .map_err(|error| format!("cannot widen integer: {error}"))?
        } else if bits > 64 {
            self.builder
                .build_int_truncate(from, self.context.i64_type(), "decimal_int64")
                .map_err(|error| format!("cannot narrow integer: {error}"))?
        } else {
            from
        };
        let function_name = if signed {
            "__bid64_from_int64"
        } else {
            "__bid64_from_uint64"
        };
        let function = self.bid_function(
            function_name,
            &[self.context.i64_type().into()],
            self.context.i64_type().into(),
        )?;
        let converted = self
            .builder
            .build_call(function, &[wide.into()], "decimal_from_int")
            .map_err(|error| format!("cannot convert integer: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "integer conversion produced no value".to_string())?;
        match to {
            8 => Ok(converted),
            4 => self.convert_decimal_width(converted, 8, 4),
            _ => self.convert_decimal_width(converted, 8, 16),
        }
    }

    /// Converts decimal to binary float via libgcc.
    fn convert_decimal_to_float(
        &mut self,
        value: BasicValueEnum<'ctx>,
        from: u8,
        to: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let (value, width) = if from == 4 {
            let widened = self.convert_decimal_width(value, 4, 8)?;
            (widened.into_int_value(), 8)
        } else {
            (value.into_int_value(), from)
        };
        let name = if width == 8 {
            if to == 4 {
                "__bid64_to_binary32"
            } else {
                "__bid64_to_binary64"
            }
        } else if to == 4 {
            "__bid128_to_binary32"
        } else {
            "__bid128_to_binary64"
        };
        let input: BasicTypeEnum<'ctx> = if width == 8 {
            self.context.i64_type().into()
        } else {
            self.context.i128_type().into()
        };
        let output: BasicTypeEnum<'ctx> = if to == 4 {
            self.context.f32_type().into()
        } else {
            self.context.f64_type().into()
        };
        let function = self.bid_function(name, &[input], output)?;
        self.builder
            .build_call(function, &[value.into()], "decimal_to_float")
            .map_err(|error| format!("cannot convert decimal to float: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal conversion produced no value".to_string())
    }

    fn convert(
        &mut self,
        value: BasicValueEnum<'ctx>,
        source: TypeId,
        target: TypeId,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if source == target {
            return Ok(value);
        }
        let source_kind = self.sema.types.get(source).clone();
        let target_kind = self.sema.types.get(target).clone();
        let target_llvm = self.llvm_type(target)?;
        match (&source_kind, &target_kind) {
            (Type::Decimal { bytes }, Type::Decimal { bytes: to_bytes }) => {
                self.convert_decimal_width(value, *bytes, *to_bytes)
            }
            (
                Type::Decimal { bytes },
                Type::Integer {
                    signed,
                    bytes: to_bytes,
                },
            ) => self.convert_decimal_to_integer(value, *bytes, *signed, *to_bytes),
            (Type::Integer { signed, .. }, Type::Decimal { bytes }) => {
                self.convert_integer_to_decimal(value, *signed, *bytes)
            }
            (Type::Boolean, Type::Decimal { bytes }) => {
                self.convert_integer_to_decimal(value, false, *bytes)
            }
            (Type::Decimal { bytes }, Type::Float { bytes: to_bytes }) => {
                self.convert_decimal_to_float(value, *bytes, *to_bytes)
            }
            (Type::Float { bytes }, Type::Decimal { bytes: to_bytes }) => {
                self.convert_float_to_decimal(value, *bytes, *to_bytes)
            }
            (Type::Boolean, Type::Integer { .. }) => {
                let from = value.into_int_value();
                let target_int = target_llvm.into_int_type();
                let from = self
                    .builder
                    .build_int_z_extend(from, target_int, "bool_to_int")
                    .map_err(|error| format!("cannot convert: {error}"))?;
                Ok(from.into())
            }
            (Type::Integer { .. }, Type::Boolean) => {
                let from = value.into_int_value();
                let zero = from.get_type().const_zero();
                let condition = self
                    .builder
                    .build_int_compare(IntPredicate::NE, from, zero, "to_bool")
                    .map_err(|error| format!("cannot convert: {error}"))?;
                Ok(self
                    .builder
                    .build_int_z_extend(condition, self.context.i8_type(), "bool")
                    .map_err(|error| format!("cannot convert: {error}"))?
                    .into())
            }
            (Type::Integer { signed, bytes }, Type::Integer { .. }) => {
                let from = value.into_int_value();
                let target_int = target_llvm.into_int_type();
                let from_bits = u32::from(*bytes) * 8;
                let to_bits = target_int.get_bit_width();
                if to_bits == from_bits {
                    Ok(from.into())
                } else if to_bits > from_bits {
                    let result = if *signed {
                        self.builder.build_int_s_extend(from, target_int, "cast")
                    } else {
                        self.builder.build_int_z_extend(from, target_int, "cast")
                    };
                    Ok(result
                        .map_err(|error| format!("cannot convert: {error}"))?
                        .into())
                } else {
                    Ok(self
                        .builder
                        .build_int_truncate(from, target_int, "cast")
                        .map_err(|error| format!("cannot convert: {error}"))?
                        .into())
                }
            }
            (Type::Float { bytes: from_bytes }, Type::Float { bytes: to_bytes }) => {
                let from = value.into_float_value();
                let target_float = target_llvm.into_float_type();
                if from_bytes == to_bytes {
                    Ok(from.into())
                } else if to_bytes > from_bytes {
                    Ok(self
                        .builder
                        .build_float_ext(from, target_float, "cast")
                        .map_err(|error| format!("cannot convert: {error}"))?
                        .into())
                } else {
                    Ok(self
                        .builder
                        .build_float_trunc(from, target_float, "cast")
                        .map_err(|error| format!("cannot convert: {error}"))?
                        .into())
                }
            }
            (Type::Integer { signed, .. }, Type::Float { .. }) => {
                let from = value.into_int_value();
                let target_float = target_llvm.into_float_type();
                let result = if *signed {
                    self.builder
                        .build_signed_int_to_float(from, target_float, "cast")
                } else {
                    self.builder
                        .build_unsigned_int_to_float(from, target_float, "cast")
                };
                Ok(result
                    .map_err(|error| format!("cannot convert: {error}"))?
                    .into())
            }
            (Type::Float { .. }, Type::Integer { signed, bytes }) => {
                // Out-of-range values must wrap (§3.2), so reduce the value
                // modulo 2^bits before the (undefined-behaviour) float-to-int
                // conversion.
                let from = value.into_float_value();
                let f64_type = self.context.f64_type();
                let wide = if from.get_type() == f64_type {
                    from
                } else {
                    self.builder
                        .build_float_ext(from, f64_type, "cast_f64")
                        .map_err(|error| format!("cannot convert: {error}"))?
                };
                // NaN is not convertible by IEEE 754; pick a deterministic
                // wrapped result instead of leaving a poison value (§3.2).
                let is_nan = self
                    .builder
                    .build_float_compare(FloatPredicate::UNO, wide, wide, "cast_nan")
                    .map_err(|error| format!("cannot convert: {error}"))?;
                let bits = u32::from(*bytes) * 8;
                let modulus = f64_type.const_float((2.0f64).powi(bits as i32));
                let reduced = self
                    .builder
                    .build_float_rem(wide, modulus, "cast_mod")
                    .map_err(|error| format!("cannot convert: {error}"))?;
                // Move negative remainders into [0, 2^bits).
                let is_negative = self
                    .builder
                    .build_float_compare(
                        FloatPredicate::OLT,
                        reduced,
                        f64_type.const_zero(),
                        "cast_neg",
                    )
                    .map_err(|error| format!("cannot convert: {error}"))?;
                let shifted = self
                    .builder
                    .build_float_add(reduced, modulus, "cast_shift")
                    .map_err(|error| format!("cannot convert: {error}"))?;
                let wrapped = self
                    .builder
                    .build_select(is_negative, shifted, reduced, "cast_wrap")
                    .map_err(|error| format!("cannot convert: {error}"))?
                    .into_float_value();
                let target_int = target_llvm.into_int_type();
                let result = if *signed {
                    // Reinterpret the unsigned remainder as a two's-complement
                    // value of the target width.
                    let half = f64_type.const_float((2.0f64).powi(bits.saturating_sub(1) as i32));
                    let above_half = self
                        .builder
                        .build_float_compare(FloatPredicate::OGE, wrapped, half, "cast_signed")
                        .map_err(|error| format!("cannot convert: {error}"))?;
                    let signed_value = self
                        .builder
                        .build_float_sub(wrapped, modulus, "cast_twos")
                        .map_err(|error| format!("cannot convert: {error}"))?;
                    let chosen = self
                        .builder
                        .build_select(above_half, signed_value, wrapped, "cast_signed_value")
                        .map_err(|error| format!("cannot convert: {error}"))?
                        .into_float_value();
                    self.builder
                        .build_float_to_signed_int(chosen, target_int, "cast")
                } else {
                    self.builder
                        .build_float_to_unsigned_int(wrapped, target_int, "cast")
                };
                let converted = result.map_err(|error| format!("cannot convert: {error}"))?;
                // NaN is not convertible by IEEE 754; pick a deterministic
                // wrapped result instead of leaving a poison value (§3.2).
                let converted = self
                    .builder
                    .build_select(is_nan, target_int.const_zero(), converted, "cast_nan_value")
                    .map_err(|error| format!("cannot convert: {error}"))?
                    .into_int_value();
                Ok(converted.into())
            }
            (Type::Pointer { .. }, Type::Pointer { .. }) => Ok(value),
            (Type::Array { .. }, Type::Pointer { .. }) => {
                // Address of the array value: spill it and take the pointer.
                let array_type = self.llvm_type(source)?;
                let slot = self
                    .builder
                    .build_alloca(array_type, "array_address")
                    .map_err(|error| format!("cannot allocate array: {error}"))?;
                self.builder
                    .build_store(slot, value)
                    .map_err(|error| format!("cannot store array: {error}"))?;
                Ok(slot.into())
            }
            (Type::Pointer { .. }, Type::Array { .. }) => {
                let array_type = self.llvm_type(target)?;
                self.builder
                    .build_load(array_type, value.into_pointer_value(), "array_cast")
                    .map_err(|error| format!("cannot convert pointer: {error}"))
            }
            // Reinterpret the same bytes with a different element shape
            // (§3.6.1); sema only allows equal sizes here.
            (Type::Array { .. }, Type::Array { .. }) => {
                let source_type = self.llvm_type(source)?;
                let target_type = self.llvm_type(target)?;
                let slot = self
                    .builder
                    .build_alloca(source_type, "array_shape")
                    .map_err(|error| format!("cannot allocate array: {error}"))?;
                self.builder
                    .build_store(slot, value)
                    .map_err(|error| format!("cannot store array: {error}"))?;
                self.builder
                    .build_load(target_type, slot, "array_shape_value")
                    .map_err(|error| format!("cannot convert array: {error}"))
            }
            // Enumerations convert explicitly to and from integer types through
            // their underlying type (§3.7.4).
            (Type::Named(index), Type::Integer { .. }) => {
                let underlying = self.sema.type_defs[*index as usize]
                    .underlying
                    .ok_or_else(|| "only enumerations can be cast to integers".to_string())?;
                self.convert(value, underlying, target)
            }
            (Type::Integer { .. }, Type::Named(index)) => {
                let underlying = self.sema.type_defs[*index as usize]
                    .underlying
                    .ok_or_else(|| "only enumerations can be cast from integers".to_string())?;
                self.convert(value, source, underlying)
            }
            // Class and interface values are references (§3.4): converting
            // between them reuses the reference, which sema has already checked.
            (Type::Named(left), Type::Named(right)) => {
                let left_kind = self.sema.type_defs[*left as usize].kind;
                let right_kind = self.sema.type_defs[*right as usize].kind;
                if matches!(left_kind, TypeDefKind::Class | TypeDefKind::Interface)
                    && matches!(right_kind, TypeDefKind::Class | TypeDefKind::Interface)
                {
                    Ok(value)
                } else {
                    Err(format!(
                        "unsupported cast from '{}' to '{}'",
                        self.sema.spelling(source),
                        self.sema.spelling(target)
                    ))
                }
            }
            _ => Err(format!(
                "unsupported cast from '{}' to '{}'",
                self.sema.spelling(source),
                self.sema.spelling(target)
            )),
        }
    }

    fn gen_unary_expr(
        &mut self,
        node: NodeId,
        unary: &UnaryExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if let Some(Resolution::Operator { method }) = self.sema.resolutions[node as usize].clone()
        {
            return self.gen_operator_call_nodes(method, &[unary.operand]);
        }
        self.gen_unary_expr_impl(node, unary)
    }

    fn gen_unary_expr_impl(
        &mut self,
        node: NodeId,
        unary: &UnaryExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let operand = self.gen_expr(unary.operand)?;
        let ty = self.type_of(node);
        match unary.op {
            UnaryOp::Negate => {
                if let Type::Decimal { bytes } = self.sema.types.get(ty).clone() {
                    return self.gen_decimal_negate(bytes, operand);
                }
                let llvm_type = self.llvm_type(ty)?;
                match llvm_type {
                    BasicTypeEnum::IntType(int_type) => Ok(self
                        .builder
                        .build_int_sub(int_type.const_zero(), operand.into_int_value(), "negate")
                        .map_err(|error| format!("cannot negate: {error}"))?
                        .into()),
                    BasicTypeEnum::FloatType(float_type) => Ok(self
                        .builder
                        .build_float_sub(
                            float_type.const_zero(),
                            operand.into_float_value(),
                            "negate",
                        )
                        .map_err(|error| format!("cannot negate: {error}"))?
                        .into()),
                    _ => Err("cannot negate this value".to_string()),
                }
            }
            UnaryOp::LogicalNot => {
                let value = operand.into_int_value();
                let value = self.as_boolean_i1(value);
                let not = self
                    .builder
                    .build_not(value, "not")
                    .map_err(|error| format!("cannot negate boolean: {error}"))?;
                Ok(self
                    .builder
                    .build_int_z_extend(not, self.context.i8_type(), "not_bool")
                    .map_err(|error| format!("cannot negate boolean: {error}"))?
                    .into())
            }
            UnaryOp::BitwiseNot => {
                let value = operand.into_int_value();
                let result = self
                    .builder
                    .build_not(value, "bitnot")
                    .map_err(|error| format!("cannot invert bits: {error}"))?;
                Ok(result.into())
            }
            UnaryOp::Dereference => {
                let target = match self.sema.types.get(self.type_of(unary.operand)).clone() {
                    Type::Pointer {
                        target: Some(target),
                    } => target,
                    _ => return Err("cannot dereference this value".to_string()),
                };
                if matches!(self.sema.types.get(target), Type::Function { .. }) {
                    // A pointer to a function value is the function value itself.
                    return Ok(operand);
                }
                let llvm_type = self.llvm_type(target)?;
                self.builder
                    .build_load(llvm_type, operand.into_pointer_value(), "deref")
                    .map_err(|error| format!("cannot dereference: {error}"))
            }
            UnaryOp::Reference => {
                let operand_type = self.type_of(unary.operand);
                if matches!(self.sema.types.get(operand_type), Type::Function { .. }) {
                    // Function values are already pointers (closure objects).
                    return self.gen_expr(unary.operand);
                }
                let address = self
                    .gen_lvalue(unary.operand)?
                    .ok_or_else(|| "reference operand is not addressable".to_string())?;
                Ok(address.into())
            }
        }
    }

    fn gen_binary_expr(
        &mut self,
        node: NodeId,
        binary: &BinaryExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        match self.sema.resolutions[node as usize].clone() {
            Some(Resolution::Operator { method }) => {
                return self.gen_operator_call_nodes(method, &[binary.left, binary.right]);
            }
            Some(Resolution::DerivedNotEqual { method }) => {
                let result = self.gen_operator_call_nodes(method, &[binary.left, binary.right])?;
                return self.negate_boolean(result);
            }
            Some(Resolution::DerivedComparison { ordering, equality }) => {
                let left = self.gen_expr(binary.left)?;
                let right = self.gen_expr(binary.right)?;
                let ordering_result = self.gen_operator_call(ordering, vec![left, right])?;
                let left = self.gen_expr(binary.left)?;
                let right = self.gen_expr(binary.right)?;
                let equality_result = self.gen_operator_call(equality, vec![left, right])?;
                return self.or_booleans(ordering_result, equality_result);
            }
            _ => {}
        }
        self.gen_binary_expr_impl(node, binary)
    }

    fn gen_binary_expr_impl(
        &mut self,
        node: NodeId,
        binary: &BinaryExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let operand_type = self.type_of(binary.left);
        if let Some(value) = self.gen_pointer_arithmetic(node, binary)? {
            return Ok(value);
        }
        match binary.op {
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr => self.gen_logical(binary),
            _ => {
                let left = self.gen_expr(binary.left)?;
                let right = self.gen_expr(binary.right)?;
                let _ = node;
                match binary.op {
                    BinaryOp::Add
                    | BinaryOp::Subtract
                    | BinaryOp::Multiply
                    | BinaryOp::Divide
                    | BinaryOp::Remainder
                    | BinaryOp::BitwiseAnd
                    | BinaryOp::BitwiseOr
                    | BinaryOp::BitwiseXor
                    | BinaryOp::ShiftLeft
                    | BinaryOp::ShiftRight
                    | BinaryOp::CircularShiftLeft
                    | BinaryOp::CircularShiftRight => {
                        self.build_arithmetic(binary.op, left, right, operand_type, binary.left)
                    }
                    _ => Ok(self
                        .build_comparison(binary.op, left, right, operand_type)?
                        .into()),
                }
            }
        }
    }

    /// Widens a pointer offset to `i64` preserving its sign, so negative offsets
    /// address lower memory instead of wrapping to a huge positive index.
    fn pointer_offset(&mut self, value: IntValue<'ctx>) -> Result<IntValue<'ctx>, String> {
        let i64_type = self.context.i64_type();
        let bits = value.get_type().get_bit_width();
        if bits == 64 {
            return Ok(value);
        }
        if bits > 64 {
            return self
                .builder
                .build_int_truncate(value, i64_type, "offset64")
                .map_err(|error| format!("cannot convert offset: {error}"));
        }
        self.builder
            .build_int_s_extend(value, i64_type, "offset64")
            .map_err(|error| format!("cannot convert offset: {error}"))
    }

    /// Lowers built-in pointer arithmetic (§3.6.2). The unit is the size of the
    /// pointee, or one byte for a target-less pointer.
    fn gen_pointer_arithmetic(
        &mut self,
        node: NodeId,
        binary: &BinaryExpr,
    ) -> Result<Option<BasicValueEnum<'ctx>>, String> {
        let left_type = self.type_of(binary.left);
        let right_type = self.type_of(binary.right);
        let left_pointer = matches!(self.sema.types.get(left_type), Type::Pointer { .. });
        let right_pointer = matches!(self.sema.types.get(right_type), Type::Pointer { .. });
        let unit = |pointer: TypeId, sema: &SemaResult| match sema.types.get(pointer) {
            Type::Pointer {
                target: Some(target),
            } => sema.size_align(*target).0.max(1),
            _ => 1,
        };
        match binary.op {
            BinaryOp::Add if left_pointer && !right_pointer => {
                let base = self.gen_expr(binary.left)?.into_pointer_value();
                let index = self.gen_expr(binary.right)?.into_int_value();
                let index = self.pointer_offset(index)?;
                let element = unit(left_type, self.sema);
                let address = self.address_with_size(base, element, index)?;
                Ok(Some(address.into()))
            }
            BinaryOp::Add if right_pointer && !left_pointer => {
                let base = self.gen_expr(binary.right)?.into_pointer_value();
                let index = self.gen_expr(binary.left)?.into_int_value();
                let index = self.pointer_offset(index)?;
                let element = unit(right_type, self.sema);
                let address = self.address_with_size(base, element, index)?;
                Ok(Some(address.into()))
            }
            BinaryOp::Subtract if left_pointer && !right_pointer => {
                let base = self.gen_expr(binary.left)?.into_pointer_value();
                let offset = self.gen_expr(binary.right)?.into_int_value();
                let offset = self.pointer_offset(offset)?;
                let negated = self
                    .builder
                    .build_int_neg(offset, "negate_offset")
                    .map_err(|error| format!("cannot negate offset: {error}"))?;
                let element = unit(left_type, self.sema);
                let address = self.address_with_size(base, element, negated)?;
                Ok(Some(address.into()))
            }
            BinaryOp::Subtract if left_pointer && right_pointer => {
                let left = self.gen_expr(binary.left)?.into_pointer_value();
                let right = self.gen_expr(binary.right)?.into_pointer_value();
                let i64_type = self.context.i64_type();
                let left_integer = self
                    .builder
                    .build_ptr_to_int(left, i64_type, "left_address")
                    .map_err(|error| format!("cannot convert pointer: {error}"))?;
                let right_integer = self
                    .builder
                    .build_ptr_to_int(right, i64_type, "right_address")
                    .map_err(|error| format!("cannot convert pointer: {error}"))?;
                let difference = self
                    .builder
                    .build_int_sub(left_integer, right_integer, "difference")
                    .map_err(|error| format!("cannot subtract pointers: {error}"))?;
                let element = i64_type.const_int(unit(left_type, self.sema), false);
                let count = self
                    .builder
                    .build_int_signed_div(difference, element, "element_count")
                    .map_err(|error| format!("cannot divide addresses: {error}"))?;
                let _ = node;
                Ok(Some(count.into()))
            }
            _ => Ok(None),
        }
    }

    /// Converts a decimal floating literal into a BID value at runtime by
    /// constructing the integer coefficient and applying its decimal scale.
    fn gen_decimal_float_literal(
        &mut self,
        raw: &str,
        bytes: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if let Some(constant) = self.decimal_literal_constant(bytes, raw) {
            return Ok(constant);
        }
        let raw = raw.trim();
        let (negative, mantissa, exponent) =
            if let Some((mantissa, exponent)) = raw.split_once(['e', 'E']) {
                let exponent: i32 = exponent
                    .parse()
                    .map_err(|_| "invalid decimal literal exponent".to_string())?;
                (
                    mantissa.starts_with('-'),
                    mantissa.trim_start_matches('-'),
                    exponent,
                )
            } else {
                (raw.starts_with('-'), raw.trim_start_matches('-'), 0)
            };
        let (integer_part, fraction_part) = mantissa
            .split_once('.')
            .map_or((mantissa, ""), |(integer, fraction)| (integer, fraction));
        let digits = format!("{integer_part}{fraction_part}");
        let digits = digits.trim_start_matches('0');
        let coefficient: i64 = if digits.is_empty() {
            0
        } else {
            digits
                .parse()
                .map_err(|_| "decimal literal coefficient is too large".to_string())?
        };
        let scale = exponent - fraction_part.len() as i32;
        let mut value = self.gen_decimal_integer_literal(bytes, coefficient)?;
        let ten = self.gen_decimal_integer_literal(bytes, 10)?;
        for _ in 0..scale.unsigned_abs() {
            value = if scale > 0 {
                self.gen_decimal_binary(BinaryOp::Multiply, value, ten, bytes)?
            } else {
                self.gen_decimal_binary(BinaryOp::Divide, value, ten, bytes)?
            };
        }
        if negative {
            value = self.gen_decimal_negate(bytes, value)?;
        }
        Ok(value)
    }

    /// Encodes a decimal literal directly as a BID constant when its
    /// coefficient fits the target width (Draft 1.173 §3.2, BID).
    fn decimal_literal_constant(&mut self, bytes: u8, raw: &str) -> Option<BasicValueEnum<'ctx>> {
        let raw = raw.trim();
        let (negative, unsigned) = match raw.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => {
                let exponent: i32 = exponent.parse().ok()?;
                (mantissa, exponent)
            }
            None => (unsigned, 0),
        };
        let (integer_part, fraction_part) = mantissa
            .split_once('.')
            .map_or((mantissa, ""), |(integer, fraction)| (integer, fraction));
        let digits = format!("{integer_part}{fraction_part}");
        let mut digits = digits.trim_start_matches('0').to_string();
        if digits.is_empty() {
            return self.decimal_special_or_zero(bytes, negative);
        }
        let (precision, coefficient_bits, bias) = match bytes {
            4 => (7usize, 23u32, 101i32),
            8 => (16, 53, 398),
            _ => (34, 113, 6176),
        };
        let mut scale = exponent - fraction_part.len() as i32;
        while digits.len() > precision && digits.ends_with('0') {
            digits.pop();
            scale += 1;
        }
        if digits.len() > precision {
            return None;
        }
        let coefficient: u128 = digits.parse().ok()?;
        if coefficient >= (1u128 << coefficient_bits) {
            return None;
        }
        let biased = scale + bias;
        let max_exponent =
            (1 << (if bytes == 4 {
                8
            } else if bytes == 8 {
                10
            } else {
                14
            })) - 1;
        if biased < 0 || biased > max_exponent {
            return None;
        }
        let mut value = ((biased as u128) << coefficient_bits) | coefficient;
        if negative {
            value |= 1u128
                << (if bytes == 4 {
                    31
                } else if bytes == 8 {
                    63
                } else {
                    127
                });
        }
        let constant = match bytes {
            4 => BasicValueEnum::IntValue(self.context.i32_type().const_int(value as u64, false)),
            8 => BasicValueEnum::IntValue(self.context.i64_type().const_int(value as u64, false)),
            _ => {
                let int_type = self.context.i128_type();
                BasicValueEnum::IntValue(
                    int_type.const_int_arbitrary_precision(&[value as u64, (value >> 64) as u64]),
                )
            }
        };
        Some(constant)
    }

    fn decimal_special_or_zero(
        &mut self,
        bytes: u8,
        negative: bool,
    ) -> Option<BasicValueEnum<'ctx>> {
        let int_type = match bytes {
            4 => self.context.i32_type(),
            8 => self.context.i64_type(),
            _ => self.context.i128_type(),
        };
        let value = if negative {
            1u128
                << (if bytes == 4 {
                    31
                } else if bytes == 8 {
                    63
                } else {
                    127
                })
        } else {
            0
        };
        Some(BasicValueEnum::IntValue(match bytes {
            4 => int_type.const_int(value as u64, false),
            8 => int_type.const_int(value as u64, false),
            _ => int_type.const_int_arbitrary_precision(&[value as u64, (value >> 64) as u64]),
        }))
    }

    /// Converts an integer literal to a BID decimal value.
    fn gen_decimal_integer_literal(
        &mut self,
        bytes: u8,
        value: i64,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        if let Some(constant) = self.decimal_literal_constant(bytes, &value.to_string()) {
            return Ok(constant);
        }
        let integer = self.context.i64_type().const_int(value as u64, false);
        let from = if bytes == 16 {
            "__bid128_from_int64"
        } else {
            "__bid64_from_int64"
        };
        let return_type = if bytes == 16 {
            self.context.i128_type()
        } else {
            self.context.i64_type()
        };
        let function =
            self.bid_function(from, &[self.context.i64_type().into()], return_type.into())?;
        let converted = self
            .builder
            .build_call(function, &[integer.into()], "decimal_literal")
            .map_err(|error| format!("cannot convert decimal literal: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal conversion produced no value".to_string())?;
        if bytes == 4 {
            let narrow = self.bid_function(
                "__bid64_to_bid32",
                &[self.context.i64_type().into()],
                self.context.i32_type().into(),
            )?;
            Ok(self
                .builder
                .build_call(narrow, &[converted.into()], "decimal32_literal")
                .map_err(|error| format!("cannot narrow decimal literal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?)
        } else {
            Ok(converted)
        }
    }

    /// BID unary negation via libgcc.
    fn gen_decimal_negate(
        &mut self,
        bytes: u8,
        operand: BasicValueEnum<'ctx>,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let int_type = match bytes {
            4 => self.context.i32_type(),
            8 => self.context.i64_type(),
            _ => self.context.i128_type(),
        };
        let (value, width) = if bytes == 4 {
            let to64 = self.bid_function(
                "__bid32_to_bid64",
                &[int_type.into()],
                self.context.i64_type().into(),
            )?;
            let value = self
                .builder
                .build_call(to64, &[operand.into_int_value().into()], "negate64")
                .map_err(|error| format!("cannot widen decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?
                .into_int_value();
            (value, 8)
        } else {
            (operand.into_int_value(), bytes)
        };
        let wide_type = if width == 8 {
            self.context.i64_type()
        } else {
            self.context.i128_type()
        };
        let name = if width == 8 {
            "__bid64_negate"
        } else {
            "__bid128_negate"
        };
        let function = self.bid_function(name, &[wide_type.into()], wide_type.into())?;
        let result = self
            .builder
            .build_call(function, &[value.into()], "decimal_negate")
            .map_err(|error| format!("cannot negate decimal: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal negation produced no value".to_string())?;
        if bytes == 4 {
            let narrow = self.bid_function(
                "__bid64_to_bid32",
                &[self.context.i64_type().into()],
                self.context.i32_type().into(),
            )?;
            Ok(self
                .builder
                .build_call(narrow, &[result.into()], "decimal32_negate")
                .map_err(|error| format!("cannot narrow decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?)
        } else {
            Ok(result)
        }
    }

    /// Declares or reuses a libgcc BID runtime function (Draft 1.173 §13).
    fn bid_function(
        &mut self,
        name: &str,
        parameters: &[BasicTypeEnum<'ctx>],
        return_type: BasicTypeEnum<'ctx>,
    ) -> Result<FunctionValue<'ctx>, String> {
        if let Some(function) = self.module.get_function(name) {
            return Ok(function);
        }
        let parameter_metadata: Vec<BasicMetadataTypeEnum<'ctx>> =
            parameters.iter().map(|ty| (*ty).into()).collect();
        let function_type = return_type.fn_type(&parameter_metadata, false);
        Ok(self.module.add_function(name, function_type, None))
    }

    /// Calls a BID binary operation, widening decimal32 to decimal64 first.
    fn gen_decimal_binary(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
        bytes: u8,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let int_type = match bytes {
            4 => self.context.i32_type(),
            8 => self.context.i64_type(),
            _ => self.context.i128_type(),
        };
        let (left, right) = if bytes == 4 {
            let to64 = self.bid_function(
                "__bid32_to_bid64",
                &[int_type.into()],
                self.context.i64_type().into(),
            )?;
            let left = self
                .builder
                .build_call(to64, &[left.into_int_value().into()], "bid_left64")
                .map_err(|error| format!("cannot widen decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?
                .into_int_value();
            let right = self
                .builder
                .build_call(to64, &[right.into_int_value().into()], "bid_right64")
                .map_err(|error| format!("cannot widen decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?
                .into_int_value();
            (left, right)
        } else {
            (left.into_int_value(), right.into_int_value())
        };
        let width = if bytes == 4 { 8 } else { bytes };
        let function_name = match (width, op) {
            (8, BinaryOp::Add) => "__bid64_add",
            (8, BinaryOp::Subtract) => "__bid64_sub",
            (8, BinaryOp::Multiply) => "__bid64_mul",
            (8, BinaryOp::Divide) => "__bid64_div",
            (16, BinaryOp::Add) => "__bid128_add",
            (16, BinaryOp::Subtract) => "__bid128_sub",
            (16, BinaryOp::Multiply) => "__bid128_mul",
            (16, BinaryOp::Divide) => "__bid128_div",
            _ => return Err("unsupported decimal arithmetic".to_string()),
        };
        let wide_type = if width == 8 {
            self.context.i64_type()
        } else {
            self.context.i128_type()
        };
        let function = self.bid_function(
            function_name,
            &[wide_type.into(), wide_type.into()],
            wide_type.into(),
        )?;
        let result = self
            .builder
            .build_call(function, &[left.into(), right.into()], "decimal_op")
            .map_err(|error| format!("cannot compute decimal arithmetic: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal arithmetic produced no value".to_string())?;
        if bytes == 4 {
            let narrow = self.bid_function(
                "__bid64_to_bid32",
                &[self.context.i64_type().into()],
                self.context.i32_type().into(),
            )?;
            Ok(self
                .builder
                .build_call(narrow, &[result.into()], "decimal32")
                .map_err(|error| format!("cannot narrow decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?)
        } else {
            Ok(result)
        }
    }

    /// BID comparison via libgcc, returning an i1.
    fn gen_decimal_comparison(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
        bytes: u8,
    ) -> Result<IntValue<'ctx>, String> {
        let int_type = match bytes {
            4 => self.context.i32_type(),
            8 => self.context.i64_type(),
            _ => self.context.i128_type(),
        };
        let (left, right) = if bytes == 4 {
            let to64 = self.bid_function(
                "__bid32_to_bid64",
                &[int_type.into()],
                self.context.i64_type().into(),
            )?;
            let left = self
                .builder
                .build_call(to64, &[left.into_int_value().into()], "bid_left64")
                .map_err(|error| format!("cannot widen decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?
                .into_int_value();
            let right = self
                .builder
                .build_call(to64, &[right.into_int_value().into()], "bid_right64")
                .map_err(|error| format!("cannot widen decimal: {error}"))?
                .try_as_basic_value()
                .basic()
                .ok_or_else(|| "decimal conversion produced no value".to_string())?
                .into_int_value();
            (left, right)
        } else {
            (left.into_int_value(), right.into_int_value())
        };
        let width = if bytes == 4 { 8 } else { bytes };
        let suffix = match op {
            BinaryOp::Equal => "quiet_equal",
            BinaryOp::NotEqual => "quiet_not_equal",
            BinaryOp::Less => "quiet_less",
            BinaryOp::Greater => "quiet_greater",
            BinaryOp::LessEqual => "quiet_less_equal",
            BinaryOp::GreaterEqual => "quiet_greater_equal",
            _ => return Err("unsupported decimal comparison".to_string()),
        };
        let name = if width == 8 {
            format!("__bid64_{suffix}")
        } else {
            format!("__bid128_{suffix}")
        };
        let wide_type = if width == 8 {
            self.context.i64_type()
        } else {
            self.context.i128_type()
        };
        let function = self.bid_function(
            &name,
            &[wide_type.into(), wide_type.into()],
            self.context.i32_type().into(),
        )?;
        let result = self
            .builder
            .build_call(function, &[left.into(), right.into()], "decimal_cmp")
            .map_err(|error| format!("cannot compare decimals: {error}"))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| "decimal comparison produced no value".to_string())?
            .into_int_value();
        let condition = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                result,
                self.context.i32_type().const_zero(),
                "decimal_true",
            )
            .map_err(|error| format!("cannot test decimal comparison: {error}"))?;
        self.extend_bool(condition)
    }

    fn build_arithmetic(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
        ty: TypeId,
        node: NodeId,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        match self.sema.types.get(ty).clone() {
            Type::Decimal { bytes } => self.gen_decimal_binary(op, left, right, bytes),
            Type::Integer { signed, .. } => {
                let left = left.into_int_value();
                let right = right.into_int_value();
                let int_type = left.get_type();
                let result = match op {
                    BinaryOp::Add => self.builder.build_int_add(left, right, "add"),
                    BinaryOp::Subtract => self.builder.build_int_sub(left, right, "sub"),
                    BinaryOp::Multiply => self.builder.build_int_mul(left, right, "mul"),
                    BinaryOp::Divide | BinaryOp::Remainder => {
                        self.emit_division_by_zero_check(right, node)?;
                        if signed {
                            // INT_MIN / -1 overflows; the spec's arithmetic wraps
                            // (§3.2), so select the wrapped result instead of
                            // leaving the operation's poison value in place.
                            let minus_one = int_type.const_all_ones();
                            let is_minus_one = self
                                .builder
                                .build_int_compare(
                                    IntPredicate::EQ,
                                    right,
                                    minus_one,
                                    "is_minus_one",
                                )
                                .map_err(|error| format!("cannot compare divisor: {error}"))?;
                            // Avoid executing the hardware division for the
                            // overflowing case: branch instead of selecting.
                            let function = self.current_llvm_function()?;
                            let special_block =
                                self.context.append_basic_block(function, "div_overflow");
                            let normal_block =
                                self.context.append_basic_block(function, "div_normal");
                            let merge_block =
                                self.context.append_basic_block(function, "div_merge");
                            self.builder
                                .build_conditional_branch(is_minus_one, special_block, normal_block)
                                .map_err(|error| format!("cannot branch: {error}"))?;
                            self.builder.position_at_end(normal_block);
                            let regular = if op == BinaryOp::Divide {
                                self.builder.build_int_signed_div(left, right, "div")
                            } else {
                                self.builder.build_int_signed_rem(left, right, "rem")
                            }
                            .map_err(|error| format!("cannot compute signed division: {error}"))?;
                            self.builder
                                .build_unconditional_branch(merge_block)
                                .map_err(|error| format!("cannot branch: {error}"))?;
                            self.builder.position_at_end(special_block);
                            let wrapped = if op == BinaryOp::Divide {
                                self.builder
                                    .build_int_sub(int_type.const_zero(), left, "wrapped_div")
                                    .map_err(|error| format!("cannot wrap division: {error}"))?
                            } else {
                                int_type.const_zero()
                            };
                            self.builder
                                .build_unconditional_branch(merge_block)
                                .map_err(|error| format!("cannot branch: {error}"))?;
                            self.builder.position_at_end(merge_block);
                            let phi = self
                                .builder
                                .build_phi(int_type, "signed_div")
                                .map_err(|error| format!("cannot build phi: {error}"))?;
                            phi.add_incoming(&[
                                (&regular, normal_block),
                                (&wrapped, special_block),
                            ]);
                            Ok(phi.as_basic_value().into_int_value())
                        } else if op == BinaryOp::Divide {
                            self.builder.build_int_unsigned_div(left, right, "div")
                        } else {
                            self.builder.build_int_unsigned_rem(left, right, "rem")
                        }
                    }
                    BinaryOp::BitwiseAnd => self.builder.build_and(left, right, "and"),
                    BinaryOp::BitwiseOr => self.builder.build_or(left, right, "or"),
                    BinaryOp::BitwiseXor => self.builder.build_xor(left, right, "xor"),
                    BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                        let bits = int_type.get_bit_width();
                        let mask = int_type.const_int(u64::from(bits - 1), false);
                        let masked = self
                            .builder
                            .build_and(right, mask, "shift_count")
                            .map_err(|error| format!("cannot mask shift count: {error}"))?;
                        if op == BinaryOp::ShiftLeft {
                            self.builder.build_left_shift(left, masked, "shl")
                        } else {
                            // §4.9.14 defines `>>` as a logical (zero-filling)
                            // right shift, even for signed integer operands.
                            let _ = signed;
                            self.builder.build_right_shift(left, masked, false, "shift")
                        }
                    }
                    BinaryOp::CircularShiftLeft | BinaryOp::CircularShiftRight => {
                        // §4.9.15/§4.9.16: rotate by `count mod width`, filling
                        // with the shifted-out bits and never sign-extending.
                        let bits = int_type.get_bit_width();
                        let mask = int_type.const_int(u64::from(bits - 1), false);
                        let count = self
                            .builder
                            .build_and(right, mask, "rotate_count")
                            .map_err(|error| format!("cannot mask rotate count: {error}"))?;
                        let width = int_type.const_int(u64::from(bits), false);
                        let complement = self
                            .builder
                            .build_int_sub(width, count, "rotate_complement")
                            .map_err(|error| format!("cannot compute rotate count: {error}"))?;
                        let complement = self
                            .builder
                            .build_and(complement, mask, "rotate_complement_mod")
                            .map_err(|error| format!("cannot mask rotate count: {error}"))?;
                        let first = if op == BinaryOp::CircularShiftLeft {
                            self.builder.build_left_shift(left, count, "rotate_left")
                        } else {
                            self.builder
                                .build_right_shift(left, count, false, "rotate_right")
                        }
                        .map_err(|error| format!("cannot rotate: {error}"))?;
                        let second = if op == BinaryOp::CircularShiftLeft {
                            self.builder
                                .build_right_shift(left, complement, false, "rotate_wrap")
                        } else {
                            self.builder
                                .build_left_shift(left, complement, "rotate_wrap")
                        }
                        .map_err(|error| format!("cannot rotate: {error}"))?;
                        let combined = self
                            .builder
                            .build_or(first, second, "rotate")
                            .map_err(|error| format!("cannot rotate: {error}"))?;
                        let zero = int_type.const_zero();
                        let is_zero = self
                            .builder
                            .build_int_compare(IntPredicate::EQ, count, zero, "rotate_zero")
                            .map_err(|error| format!("cannot compare rotate count: {error}"))?;
                        self.builder
                            .build_select(is_zero, left, combined, "rotate_select")
                            .map(|value| value.into_int_value())
                    }
                    _ => return Err("unsupported integer operator".to_string()),
                };
                Ok(result
                    .map_err(|error| format!("cannot build integer operation: {error}"))?
                    .into())
            }
            Type::Float { .. } => {
                let left = left.into_float_value();
                let right = right.into_float_value();
                let result = match op {
                    BinaryOp::Add => self.builder.build_float_add(left, right, "fadd"),
                    BinaryOp::Subtract => self.builder.build_float_sub(left, right, "fsub"),
                    BinaryOp::Multiply => self.builder.build_float_mul(left, right, "fmul"),
                    BinaryOp::Divide => self.builder.build_float_div(left, right, "fdiv"),
                    _ => return Err("unsupported float operator".to_string()),
                };
                Ok(result
                    .map_err(|error| format!("cannot build float operation: {error}"))?
                    .into())
            }
            _ => Err("operator is not defined for this type".to_string()),
        }
    }

    /// Throws a Built-In Library runtime exception (§5.10.1-6/9): the innermost
    /// body trap handles it, otherwise the program terminates.
    fn gen_runtime_throw(&mut self, class_name: &str) -> Result<(), String> {
        let index = self
            .sema
            .type_defs
            .iter()
            .position(|definition| definition.qualified_name == class_name)
            .ok_or_else(|| format!("missing built-in exception '{class_name}'"))?
            as u32;
        let instance = self
            .builtin_exceptions
            .get(&index)
            .ok_or_else(|| format!("missing built-in exception instance '{class_name}'"))?
            .as_pointer_value();
        let typeinfo = self
            .typeinfo_globals
            .get(&index)
            .ok_or_else(|| format!("missing built-in exception type information '{class_name}'"))?
            .as_pointer_value();
        let innermost = self
            .trap_stack
            .last()
            .map(|frame| (frame.exception_slot, frame.dispatch, frame.is_handler));
        match innermost {
            Some((slot, dispatch, false)) => {
                let typeinfo_slot =
                    self.address_with_size(slot, 1, self.context.i64_type().const_zero())?;
                let payload_slot = self.address_with_size(
                    slot,
                    1,
                    self.context
                        .i64_type()
                        .const_int(self.pointer_byte_offset(1), false),
                )?;
                self.builder
                    .build_store(typeinfo_slot, typeinfo)
                    .map_err(|error| format!("cannot raise exception: {error}"))?;
                self.builder
                    .build_store(payload_slot, instance)
                    .map_err(|error| format!("cannot raise exception: {error}"))?;
                self.builder
                    .build_unconditional_branch(dispatch)
                    .map_err(|error| format!("cannot raise exception: {error}"))?;
                let dead = self
                    .context
                    .append_basic_block(self.current_llvm_function()?, "exception_dead");
                self.builder.position_at_end(dead);
                Ok(())
            }
            _ => self.emit_abort(),
        }
    }

    fn emit_division_by_zero_check(
        &mut self,
        divisor: IntValue<'ctx>,
        _node: NodeId,
    ) -> Result<(), String> {
        let function = self.current_llvm_function()?;
        let zero = divisor.get_type().const_zero();
        let is_zero = self
            .builder
            .build_int_compare(IntPredicate::EQ, divisor, zero, "div_zero")
            .map_err(|error| format!("cannot compare divisor: {error}"))?;
        let trap_block = self.context.append_basic_block(function, "div_zero_trap");
        let continue_block = self.context.append_basic_block(function, "div_continue");
        self.builder
            .build_conditional_branch(is_zero, trap_block, continue_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(trap_block);
        self.gen_runtime_throw("DivideByZeroError")?;
        if !self.builder_terminated() {
            self.builder
                .build_unreachable()
                .map_err(|error| format!("cannot trap: {error}"))?;
        }
        self.builder.position_at_end(continue_block);
        Ok(())
    }

    fn gen_logical(&mut self, binary: &BinaryExpr) -> Result<BasicValueEnum<'ctx>, String> {
        let function = self.current_llvm_function()?;
        let left = self.gen_coerced_expr(binary.left)?.into_int_value();
        let left = self.as_boolean_i1(left);
        let right_block = self.context.append_basic_block(function, "logic_right");
        let short_block = self.context.append_basic_block(function, "logic_short");
        let end_block = self.context.append_basic_block(function, "logic_end");
        match binary.op {
            BinaryOp::LogicalAnd => {
                self.builder
                    .build_conditional_branch(left, right_block, short_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
            _ => {
                self.builder
                    .build_conditional_branch(left, short_block, right_block)
                    .map_err(|error| format!("cannot branch: {error}"))?;
            }
        }
        self.builder.position_at_end(short_block);
        let short_value = if binary.op == BinaryOp::LogicalAnd {
            self.context.bool_type().const_zero()
        } else {
            self.context.bool_type().const_int(1, false)
        };
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(right_block);
        let right = self.gen_coerced_expr(binary.right)?.into_int_value();
        let right = self.as_boolean_i1(right);
        let right_end_block = self
            .builder
            .get_insert_block()
            .ok_or_else(|| "no insert block".to_string())?;
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end_block);
        let phi = self
            .builder
            .build_phi(self.context.bool_type(), "logic")
            .map_err(|error| format!("cannot build phi: {error}"))?;
        phi.add_incoming(&[(&short_value, short_block), (&right, right_end_block)]);
        Ok(self
            .builder
            .build_int_z_extend(
                phi.as_basic_value().into_int_value(),
                self.context.i8_type(),
                "logic_bool",
            )
            .map_err(|error| format!("cannot convert boolean: {error}"))?
            .into())
    }

    /// Lowers one value-equality or comparison match pattern (§5.9.6): a
    /// user-defined operator when sema resolved one, built-in comparison
    /// otherwise.
    fn gen_pattern_comparison(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
        value_type: TypeId,
        pattern_node: NodeId,
    ) -> Result<IntValue<'ctx>, String> {
        match self.sema.resolutions[pattern_node as usize].clone() {
            Some(Resolution::Operator { method }) => {
                let result = self.gen_operator_call(method, vec![left, right])?;
                Ok(result.into_int_value())
            }
            Some(Resolution::DerivedNotEqual { method }) => {
                let result = self.gen_operator_call(method, vec![left, right])?;
                let negated = self.negate_boolean(result)?;
                Ok(negated.into_int_value())
            }
            Some(Resolution::DerivedComparison { ordering, equality }) => {
                let ordering_result = self.gen_operator_call(ordering, vec![left, right])?;
                let equality_result = self.gen_operator_call(equality, vec![left, right])?;
                let combined = self.or_booleans(ordering_result, equality_result)?;
                Ok(combined.into_int_value())
            }
            _ => self.build_comparison(op, left, right, value_type),
        }
    }

    /// Variant equality (§3.7.5): equal states and equal payloads.
    fn build_variant_comparison(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
        ty: TypeId,
        index: u32,
    ) -> Result<IntValue<'ctx>, String> {
        let negate = match op {
            BinaryOp::Equal => false,
            BinaryOp::NotEqual => true,
            _ => return Err("unsupported variant comparison".to_string()),
        };
        let (tag_type, payload_offset, states) = {
            let definition = &self.sema.type_defs[index as usize];
            (
                definition
                    .tag_type
                    .ok_or_else(|| "variant has no tag type".to_string())?,
                definition.payload_offset,
                definition.variant_states.clone(),
            )
        };
        let instance_type = self.instance_llvm_type(ty)?;
        let left_slot = self
            .builder
            .build_alloca(instance_type, "variant_left")
            .map_err(|error| format!("cannot allocate variant: {error}"))?;
        let right_slot = self
            .builder
            .build_alloca(instance_type, "variant_right")
            .map_err(|error| format!("cannot allocate variant: {error}"))?;
        self.builder
            .build_store(left_slot, left)
            .map_err(|error| format!("cannot compare variants: {error}"))?;
        self.builder
            .build_store(right_slot, right)
            .map_err(|error| format!("cannot compare variants: {error}"))?;
        let tag_llvm = self.llvm_type(tag_type)?.into_int_type();
        let zero = self.context.i64_type().const_zero();
        let left_tag_address = self.address_with_size(left_slot, 1, zero)?;
        let right_tag_address = self.address_with_size(right_slot, 1, zero)?;
        let left_tag = self
            .builder
            .build_load(tag_llvm, left_tag_address, "left_tag")
            .map_err(|error| format!("cannot compare variants: {error}"))?
            .into_int_value();
        let right_tag = self
            .builder
            .build_load(tag_llvm, right_tag_address, "right_tag")
            .map_err(|error| format!("cannot compare variants: {error}"))?
            .into_int_value();
        let tags_equal = self
            .builder
            .build_int_compare(IntPredicate::EQ, left_tag, right_tag, "tags_equal")
            .map_err(|error| format!("cannot compare variants: {error}"))?;
        let mut equal = tags_equal;
        for (state_index, state) in states.iter().enumerate() {
            let Some(payload_type) = state.payload else {
                continue;
            };
            let offset = self.context.i64_type().const_int(payload_offset, false);
            let left_address = self.address_with_size(left_slot, 1, offset)?;
            let right_address = self.address_with_size(right_slot, 1, offset)?;
            let payload_llvm = self.llvm_type(payload_type)?;
            let left_payload = self
                .builder
                .build_load(payload_llvm, left_address, "left_payload")
                .map_err(|error| format!("cannot compare variants: {error}"))?;
            let right_payload = self
                .builder
                .build_load(payload_llvm, right_address, "right_payload")
                .map_err(|error| format!("cannot compare variants: {error}"))?;
            let payload_equal =
                self.build_comparison(BinaryOp::Equal, left_payload, right_payload, payload_type)?;
            let payload_equal = self.as_boolean_i1(payload_equal);
            let same_state = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    left_tag,
                    tag_llvm.const_int(state_index as u64, false),
                    "same_state",
                )
                .map_err(|error| format!("cannot compare variants: {error}"))?;
            let state_equal = self
                .builder
                .build_and(tags_equal, payload_equal, "state_equal")
                .map_err(|error| format!("cannot compare variants: {error}"))?;
            equal = self
                .builder
                .build_select(same_state, state_equal, equal, "variant_equal")
                .map_err(|error| format!("cannot compare variants: {error}"))?
                .into_int_value();
        }
        let result = if negate {
            self.builder
                .build_not(equal, "variant_not_equal")
                .map_err(|error| format!("cannot compare variants: {error}"))?
        } else {
            equal
        };
        self.extend_bool(result)
    }

    fn build_comparison(
        &mut self,
        op: BinaryOp,
        left: BasicValueEnum<'ctx>,
        right: BasicValueEnum<'ctx>,
        ty: TypeId,
    ) -> Result<IntValue<'ctx>, String> {
        match self.sema.types.get(ty).clone() {
            Type::Decimal { bytes } => self.gen_decimal_comparison(op, left, right, bytes),
            Type::Integer { signed, .. } => {
                let left = left.into_int_value();
                let right = right.into_int_value();
                let predicate = integer_predicate(op, signed)?;
                let result = self
                    .builder
                    .build_int_compare(predicate, left, right, "compare")
                    .map_err(|error| format!("cannot compare: {error}"))?;
                self.extend_bool(result)
            }
            Type::Boolean => {
                let left = left.into_int_value();
                let right = right.into_int_value();
                let predicate = match op {
                    BinaryOp::Equal => IntPredicate::EQ,
                    BinaryOp::NotEqual => IntPredicate::NE,
                    _ => return Err("unsupported boolean comparison".to_string()),
                };
                let result = self
                    .builder
                    .build_int_compare(predicate, left, right, "compare")
                    .map_err(|error| format!("cannot compare: {error}"))?;
                self.extend_bool(result)
            }
            Type::Float { .. } => {
                let left = left.into_float_value();
                let right = right.into_float_value();
                let predicate = match op {
                    BinaryOp::Equal => FloatPredicate::OEQ,
                    BinaryOp::NotEqual => FloatPredicate::UNE,
                    BinaryOp::Less => FloatPredicate::OLT,
                    BinaryOp::Greater => FloatPredicate::OGT,
                    BinaryOp::LessEqual => FloatPredicate::OLE,
                    BinaryOp::GreaterEqual => FloatPredicate::OGE,
                    _ => return Err("unsupported float comparison".to_string()),
                };
                let result = self
                    .builder
                    .build_float_compare(predicate, left, right, "compare")
                    .map_err(|error| format!("cannot compare: {error}"))?;
                self.extend_bool(result)
            }
            Type::Named(index) => {
                let kind = self.sema.type_defs[index as usize].kind;
                if kind == TypeDefKind::Variant {
                    return self.build_variant_comparison(op, left, right, ty, index);
                }
                let underlying = self.sema.type_defs[index as usize]
                    .underlying
                    .ok_or_else(|| "unsupported comparison".to_string())?;
                self.build_comparison(op, left, right, underlying)
            }
            Type::Pointer { .. } => {
                let i64_type = self.context.i64_type();
                let left = self
                    .builder
                    .build_ptr_to_int(left.into_pointer_value(), i64_type, "left_ptr")
                    .map_err(|error| format!("cannot compare pointers: {error}"))?;
                let right = self
                    .builder
                    .build_ptr_to_int(right.into_pointer_value(), i64_type, "right_ptr")
                    .map_err(|error| format!("cannot compare pointers: {error}"))?;
                let predicate = match op {
                    BinaryOp::Equal => IntPredicate::EQ,
                    BinaryOp::NotEqual => IntPredicate::NE,
                    _ => return Err("unsupported pointer comparison".to_string()),
                };
                let result = self
                    .builder
                    .build_int_compare(predicate, left, right, "compare")
                    .map_err(|error| format!("cannot compare: {error}"))?;
                self.extend_bool(result)
            }
            _ => Err("comparison is not defined for this type".to_string()),
        }
    }

    fn extend_bool(&self, value: IntValue<'ctx>) -> Result<IntValue<'ctx>, String> {
        if value.get_type().get_bit_width() == 8 {
            Ok(value)
        } else {
            self.builder
                .build_int_z_extend(value, self.context.i8_type(), "bool_result")
                .map_err(|error| format!("cannot convert comparison: {error}"))
        }
    }

    fn as_boolean_i1(&self, value: IntValue<'ctx>) -> IntValue<'ctx> {
        if value.get_type().get_bit_width() == 1 {
            return value;
        }
        let zero = value.get_type().const_zero();
        self.builder
            .build_int_compare(IntPredicate::NE, value, zero, "as_bool")
            .expect("building a comparison cannot fail")
    }

    fn is_signed(&self, ty: TypeId) -> bool {
        matches!(self.sema.types.get(ty), Type::Integer { signed: true, .. })
    }

    fn vtable_slot(&self, receiver_type: TypeId, method: u32) -> Option<usize> {
        let Type::Named(index) = self.sema.types.get(receiver_type) else {
            return None;
        };
        let definition = &self.sema.type_defs[*index as usize];
        if definition.kind != TypeDefKind::Class {
            return None;
        }
        definition.vtable.iter().position(|entry| *entry == method)
    }

    fn gen_is_expr(
        &mut self,
        node: NodeId,
        is_expression: &IsExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        match &is_expression.target {
            IsTarget::Identifier { .. } => match self.sema.resolutions[node as usize].clone() {
                Some(Resolution::VariantState { type_id, state }) => {
                    let value = self.gen_expr(is_expression.value)?;
                    let value_llvm = self.llvm_type(self.type_of(is_expression.value))?;
                    let slot = self
                        .builder
                        .build_alloca(value_llvm, "is_variant")
                        .map_err(|error| format!("cannot allocate variant: {error}"))?;
                    self.builder
                        .build_store(slot, value)
                        .map_err(|error| format!("cannot store variant: {error}"))?;
                    let Type::Named(index) = self.sema.types.get(type_id).clone() else {
                        return Err("variant is-target requires a variant".to_string());
                    };
                    let tag_type = self.sema.type_defs[index as usize]
                        .tag_type
                        .ok_or_else(|| "variant has no tag type".to_string())?;
                    let tag_llvm = self.llvm_type(tag_type)?.into_int_type();
                    let tag_address =
                        self.address_with_size(slot, 1, self.context.i64_type().const_zero())?;
                    let tag = self
                        .builder
                        .build_load(tag_llvm, tag_address, "variant_tag")
                        .map_err(|error| format!("cannot load variant tag: {error}"))?
                        .into_int_value();
                    let condition = self
                        .builder
                        .build_int_compare(
                            IntPredicate::EQ,
                            tag,
                            tag_llvm.const_int(u64::from(state), false),
                            "is_state",
                        )
                        .map_err(|error| format!("cannot compare state: {error}"))?;
                    self.boolean_from_i1(condition)
                }
                Some(Resolution::Type(target_type)) => {
                    let Type::Named(target_index) = self.sema.types.get(target_type).clone() else {
                        return Err("is target must be a class".to_string());
                    };
                    let value = self.gen_expr(is_expression.value)?;
                    let instance = value.into_pointer_value();
                    let condition = self.emit_type_check(instance, target_type)?;
                    let _ = target_index;
                    self.boolean_from_i1(condition)
                }
                Some(Resolution::Constant { ty, value }) => {
                    let llvm_type = self.llvm_type(ty)?.into_int_type();
                    Ok(llvm_type.const_int(value as u64, false).into())
                }
                Some(Resolution::TopLevelConstant { name }) => {
                    self.gen_top_level_constant(is_expression.value, &name)
                }
                _ => Err("missing is target type".to_string()),
            },
            IsTarget::FloatSpecial { .. } => {
                let value_type = self.type_of(is_expression.value);
                if let Type::Decimal { bytes } = self.sema.types.get(value_type).clone() {
                    let value = self.gen_expr(is_expression.value)?.into_int_value();
                    let int_type = self.llvm_type(value_type)?.into_int_type();
                    let shift: u64 = match bytes {
                        4 => 26,
                        8 => 58,
                        _ => 122,
                    };
                    let combo = self
                        .builder
                        .build_right_shift(
                            value,
                            int_type.const_int(shift, false),
                            false,
                            "decimal_combo",
                        )
                        .map_err(|error| format!("cannot extract decimal combo: {error}"))?;
                    let combo = self
                        .builder
                        .build_and(combo, int_type.const_int(0x1f, false), "decimal_nan")
                        .map_err(|error| format!("cannot mask decimal combo: {error}"))?;
                    let is_nan = self
                        .builder
                        .build_int_compare(
                            IntPredicate::EQ,
                            combo,
                            int_type.const_int(0x1f, false),
                            "is_decimal_nan",
                        )
                        .map_err(|error| format!("cannot compare decimal NaN: {error}"))?;
                    self.boolean_from_i1(is_nan)
                } else {
                    let value = self.gen_expr(is_expression.value)?.into_float_value();
                    let is_nan = self
                        .builder
                        .build_float_compare(FloatPredicate::UNO, value, value, "is_not_a_number")
                        .map_err(|error| format!("cannot compare: {error}"))?;
                    self.boolean_from_i1(is_nan)
                }
            }
        }
    }

    fn boolean_from_i1(&self, value: IntValue<'ctx>) -> Result<BasicValueEnum<'ctx>, String> {
        self.builder
            .build_int_z_extend(value, self.context.i8_type(), "is_bool")
            .map(Into::into)
            .map_err(|error| format!("cannot convert boolean: {error}"))
    }

    fn gen_conditional_expr(
        &mut self,
        node: NodeId,
        conditional: &ConditionalExpr,
    ) -> Result<BasicValueEnum<'ctx>, String> {
        let function = self.current_llvm_function()?;
        let llvm_type = self.llvm_type(self.type_of(node))?;
        let condition = self.gen_expr(conditional.condition)?.into_int_value();
        let condition = self.as_boolean_i1(condition);
        let then_block = self.context.append_basic_block(function, "cond_then");
        let else_block = self.context.append_basic_block(function, "cond_else");
        let end_block = self.context.append_basic_block(function, "cond_end");
        self.builder
            .build_conditional_branch(condition, then_block, else_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(then_block);
        let then_value = self.gen_coerced_expr(conditional.then_value)?;
        let then_end = self
            .builder
            .get_insert_block()
            .ok_or_else(|| "no insert block".to_string())?;
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(else_block);
        let else_value = self.gen_coerced_expr(conditional.else_value)?;
        let else_end = self
            .builder
            .get_insert_block()
            .ok_or_else(|| "no insert block".to_string())?;
        self.builder
            .build_unconditional_branch(end_block)
            .map_err(|error| format!("cannot branch: {error}"))?;
        self.builder.position_at_end(end_block);
        let phi = self
            .builder
            .build_phi(llvm_type, "conditional")
            .map_err(|error| format!("cannot build phi: {error}"))?;
        phi.add_incoming(&[(&then_value, then_end), (&else_value, else_end)]);
        Ok(phi.as_basic_value())
    }
}

fn integer_predicate(op: BinaryOp, signed: bool) -> Result<IntPredicate, String> {
    Ok(match op {
        BinaryOp::Equal => IntPredicate::EQ,
        BinaryOp::NotEqual => IntPredicate::NE,
        BinaryOp::Less => {
            if signed {
                IntPredicate::SLT
            } else {
                IntPredicate::ULT
            }
        }
        BinaryOp::Greater => {
            if signed {
                IntPredicate::SGT
            } else {
                IntPredicate::UGT
            }
        }
        BinaryOp::LessEqual => {
            if signed {
                IntPredicate::SLE
            } else {
                IntPredicate::ULE
            }
        }
        BinaryOp::GreaterEqual => {
            if signed {
                IntPredicate::SGE
            } else {
                IntPredicate::UGE
            }
        }
        _ => return Err("unsupported integer comparison".to_string()),
    })
}

/// Rounds `value` up to a multiple of `alignment`.
fn round_up_u64(value: u64, alignment: u64) -> u64 {
    if alignment <= 1 {
        return value;
    }
    value.div_ceil(alignment) * alignment
}

/// Maps a `CallingConvention` enumeration value to an LLVM calling convention
/// (§3.6.3). The default convention returns `None` (LLVM's default).
fn llvm_calling_convention(value: i32) -> Option<u32> {
    match value {
        // LLVM's default calling convention is the C declaration convention.
        1 => None,
        4 => Some(78), // System V AMD64
        7 => Some(79), // Microsoft x64
        _ => None,
    }
}
