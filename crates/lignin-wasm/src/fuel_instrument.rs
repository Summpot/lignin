//! `wasm32` 非受信任第三方 `.wasm` 插件静态 Fuel 字节码插桩器（规格 09 §3.1）

use thiserror::Error;
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, Function, GlobalSection, GlobalType, Instruction,
    MemArg, Module, RawSection, ValType,
};
use wasmparser::{Operator, Parser, Payload};

#[derive(Clone, Copy, Debug)]
pub struct FuelInstrumentConfig {
    pub fuel_budget: u64,
    /// 仅第一方受信任插件显式置位 `true` 时跳过插桩以零开销运行
    pub trusted_uninstrumented: bool,
}

impl Default for FuelInstrumentConfig {
    fn default() -> Self {
        Self {
            fuel_budget: 100_000,
            trusted_uninstrumented: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum InstrumentError {
    #[error("failed to parse wasm module: {0}")]
    Parse(String),
    #[error("unsupported wasm construct during fuel instrumentation: {0}")]
    Unsupported(String),
}

fn emit_fuel_check(func: &mut Function, fuel_global_idx: u32) {
    func.instruction(&Instruction::GlobalGet(fuel_global_idx));
    func.instruction(&Instruction::I64Const(1));
    func.instruction(&Instruction::I64Sub);
    func.instruction(&Instruction::GlobalSet(fuel_global_idx));
    func.instruction(&Instruction::GlobalGet(fuel_global_idx));
    func.instruction(&Instruction::I64Const(0));
    func.instruction(&Instruction::I64LeS);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::Unreachable);
    func.instruction(&Instruction::End);
}

fn map_block_type(bt: wasmparser::BlockType) -> BlockType {
    match bt {
        wasmparser::BlockType::Empty => BlockType::Empty,
        wasmparser::BlockType::Type(vt) => BlockType::Result(map_val_type(vt)),
        wasmparser::BlockType::FuncType(idx) => BlockType::FunctionType(idx),
    }
}

fn map_val_type(vt: wasmparser::ValType) -> ValType {
    match vt {
        wasmparser::ValType::I32 => ValType::I32,
        wasmparser::ValType::I64 => ValType::I64,
        wasmparser::ValType::F32 => ValType::F32,
        wasmparser::ValType::F64 => ValType::F64,
        wasmparser::ValType::V128 => ValType::V128,
        _ => ValType::I32,
    }
}

fn map_mem_arg(m: wasmparser::MemArg) -> MemArg {
    let mem_idx = match m.target {
        wasmparser::MemArgTarget::Memory(idx) => idx,
        _ => 0,
    };
    MemArg {
        offset: m.offset,
        align: m.align as u32,
        target: wasm_encoder::MemArgTarget::Memory(mem_idx),
        ordering: None,
    }
}

/// 对 `.wasm` 模块执行同步静态 Fuel 字节码插桩：
/// - 在 GlobalSection 尾部追加一个可变 `i64` Fuel 计数器全局变量
/// - 在每个函数入口及每条 `loop` 回边入口注入 `fuel -= 1; if fuel <= 0 { unreachable }`
pub fn instrument_wasm_fuel(
    wasm_bytes: &[u8],
    cfg: FuelInstrumentConfig,
) -> Result<Vec<u8>, InstrumentError> {
    if cfg.trusted_uninstrumented {
        return Ok(wasm_bytes.to_vec());
    }

    let mut module = Module::new();
    let mut existing_globals = 0u32;
    let mut imported_globals = 0u32;
    let mut global_section_emitted = false;

    // 第一遍统计导入与已定义的 global 数量以确定追加的 fuel_global_idx
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let payload = payload.map_err(|e| InstrumentError::Parse(e.to_string()))?;
        match payload {
            Payload::ImportSection(reader) => {
                for imp in reader {
                    let imp = imp.map_err(|e| InstrumentError::Parse(e.to_string()))?;
                    for item in imp.into_iter() {
                        if let Ok((_, imp_desc)) = item
                            && matches!(imp_desc.ty, wasmparser::TypeRef::Global(_))
                        {
                            imported_globals += 1;
                        }
                    }
                }
            }
            Payload::GlobalSection(reader) => {
                existing_globals = reader.count();
            }
            _ => {}
        }
    }
    let fuel_global_idx = imported_globals + existing_globals;

    // 第二遍按严格 Wasm 段序重发各段：Global(6) -> Export(7) -> Start(8) -> Element(9) -> DataCount(12) -> Code(10) -> Data(11)
    let mut deferred_data: Vec<(u8, std::ops::Range<usize>)> = Vec::new();
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let payload = payload.map_err(|e| InstrumentError::Parse(e.to_string()))?;
        match payload {
            Payload::Version { .. } | Payload::End(_) => {}
            Payload::GlobalSection(reader) => {
                let mut gs = GlobalSection::new();
                for g in reader {
                    let g = g.map_err(|e| InstrumentError::Parse(e.to_string()))?;
                    let init_ops: Vec<Operator<'_>> = g
                        .init_expr
                        .get_operators_reader()
                        .into_iter()
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| InstrumentError::Parse(e.to_string()))?;
                    let init = match init_ops.first() {
                        Some(Operator::I32Const { value }) => ConstExpr::i32_const(*value),
                        Some(Operator::I64Const { value }) => ConstExpr::i64_const(*value),
                        _ => ConstExpr::i32_const(0),
                    };
                    gs.global(
                        GlobalType {
                            val_type: map_val_type(g.ty.content_type),
                            mutable: g.ty.mutable,
                            shared: g.ty.shared,
                        },
                        &init,
                    );
                }
                gs.global(
                    GlobalType {
                        val_type: ValType::I64,
                        mutable: true,
                        shared: false,
                    },
                    &ConstExpr::i64_const(cfg.fuel_budget as i64),
                );
                module.section(&gs);
                global_section_emitted = true;
            }
            Payload::DataSection(_) => {
                if let Some((id, range)) = payload.as_section() {
                    deferred_data.push((id, range.start as usize..range.end as usize));
                }
            }
            Payload::ExportSection(_)
            | Payload::StartSection { .. }
            | Payload::ElementSection(_)
            | Payload::DataCountSection { .. }
            | Payload::CodeSectionStart { .. } => {
                if !global_section_emitted {
                    let mut gs = GlobalSection::new();
                    gs.global(
                        GlobalType {
                            val_type: ValType::I64,
                            mutable: true,
                            shared: false,
                        },
                        &ConstExpr::i64_const(cfg.fuel_budget as i64),
                    );
                    module.section(&gs);
                    global_section_emitted = true;
                }
                if let Some((id, range)) = payload.as_section() {
                    if !matches!(payload, Payload::CodeSectionStart { .. }) {
                        module.section(&RawSection {
                            id,
                            data: &wasm_bytes[range.start as usize..range.end as usize],
                        });
                    }
                }
            }
            Payload::CodeSectionEntry(_) => {}
            _ => {
                if let Some((id, range)) = payload.as_section() {
                    module.section(&RawSection {
                        id,
                        data: &wasm_bytes[range.start as usize..range.end as usize],
                    });
                }
            }
        }
    }

    // 重新遍历收集并插桩全部 CodeSectionEntry
    let mut code = CodeSection::new();
    let mut has_code = false;
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let payload = payload.map_err(|e| InstrumentError::Parse(e.to_string()))?;
        if let Payload::CodeSectionEntry(body) = payload {
            has_code = true;
            let mut locals = Vec::new();
            for loc in body
                .get_locals_reader()
                .map_err(|e| InstrumentError::Parse(e.to_string()))?
            {
                let (cnt, vt) = loc.map_err(|e| InstrumentError::Parse(e.to_string()))?;
                locals.push((cnt, map_val_type(vt)));
            }
            let mut func = Function::new(locals);
            // 函数入口 Fuel 检查
            emit_fuel_check(&mut func, fuel_global_idx);

            let mut ops = body
                .get_operators_reader()
                .map_err(|e| InstrumentError::Parse(e.to_string()))?;
            while !ops.eof() {
                let op = ops.read().map_err(|e| InstrumentError::Parse(e.to_string()))?;
                match op {
                    Operator::Loop { blockty } => {
                        func.instruction(&Instruction::Loop(map_block_type(blockty)));
                        // 紧跟循环入口注入 Fuel 熔断检查
                        emit_fuel_check(&mut func, fuel_global_idx);
                    }
                    Operator::Block { blockty } => {
                        func.instruction(&Instruction::Block(map_block_type(blockty)));
                    }
                    Operator::If { blockty } => {
                        func.instruction(&Instruction::If(map_block_type(blockty)));
                    }
                    Operator::Else => {
                        func.instruction(&Instruction::Else);
                    }
                    Operator::End => {
                        func.instruction(&Instruction::End);
                    }
                    Operator::Br { relative_depth } => {
                        func.instruction(&Instruction::Br(relative_depth));
                    }
                    Operator::BrIf { relative_depth } => {
                        func.instruction(&Instruction::BrIf(relative_depth));
                    }
                    Operator::BrTable { targets } => {
                        let ls: Vec<u32> = targets
                            .targets()
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| InstrumentError::Parse(e.to_string()))?;
                        func.instruction(&Instruction::BrTable(ls.into(), targets.default()));
                    }
                    Operator::Return => {
                        func.instruction(&Instruction::Return);
                    }
                    Operator::Call { function_index } => {
                        func.instruction(&Instruction::Call(function_index));
                    }
                    Operator::CallIndirect {
                        type_index,
                        table_index,
                    } => {
                        func.instruction(&Instruction::CallIndirect {
                            type_index,
                            table_index,
                        });
                    }
                    Operator::MemorySize { mem } => {
                        func.instruction(&Instruction::MemorySize(mem));
                    }
                    Operator::MemoryGrow { mem } => {
                        func.instruction(&Instruction::MemoryGrow(mem));
                    }
                    Operator::Unreachable => {
                        func.instruction(&Instruction::Unreachable);
                    }
                    Operator::Nop => {
                        func.instruction(&Instruction::Nop);
                    }
                    Operator::Drop => {
                        func.instruction(&Instruction::Drop);
                    }
                    Operator::Select => {
                        func.instruction(&Instruction::Select);
                    }
                    Operator::LocalGet { local_index } => {
                        func.instruction(&Instruction::LocalGet(local_index));
                    }
                    Operator::LocalSet { local_index } => {
                        func.instruction(&Instruction::LocalSet(local_index));
                    }
                    Operator::LocalTee { local_index } => {
                        func.instruction(&Instruction::LocalTee(local_index));
                    }
                    Operator::GlobalGet { global_index } => {
                        func.instruction(&Instruction::GlobalGet(global_index));
                    }
                    Operator::GlobalSet { global_index } => {
                        func.instruction(&Instruction::GlobalSet(global_index));
                    }
                    Operator::I32Const { value } => {
                        func.instruction(&Instruction::I32Const(value));
                    }
                    Operator::I64Const { value } => {
                        func.instruction(&Instruction::I64Const(value));
                    }
                    Operator::I32Load { memarg } => {
                        func.instruction(&Instruction::I32Load(map_mem_arg(memarg)));
                    }
                    Operator::I32Load8U { memarg } => {
                        func.instruction(&Instruction::I32Load8U(map_mem_arg(memarg)));
                    }
                    Operator::I32Load8S { memarg } => {
                        func.instruction(&Instruction::I32Load8S(map_mem_arg(memarg)));
                    }
                    Operator::I32Load16U { memarg } => {
                        func.instruction(&Instruction::I32Load16U(map_mem_arg(memarg)));
                    }
                    Operator::I32Load16S { memarg } => {
                        func.instruction(&Instruction::I32Load16S(map_mem_arg(memarg)));
                    }
                    Operator::I64Load { memarg } => {
                        func.instruction(&Instruction::I64Load(map_mem_arg(memarg)));
                    }
                    Operator::I32Store { memarg } => {
                        func.instruction(&Instruction::I32Store(map_mem_arg(memarg)));
                    }
                    Operator::I32Store8 { memarg } => {
                        func.instruction(&Instruction::I32Store8(map_mem_arg(memarg)));
                    }
                    Operator::I32Store16 { memarg } => {
                        func.instruction(&Instruction::I32Store16(map_mem_arg(memarg)));
                    }
                    Operator::I64Store { memarg } => {
                        func.instruction(&Instruction::I64Store(map_mem_arg(memarg)));
                    }
                    Operator::I32Add => { func.instruction(&Instruction::I32Add); }
                    Operator::I32Sub => { func.instruction(&Instruction::I32Sub); }
                    Operator::I32Mul => { func.instruction(&Instruction::I32Mul); }
                    Operator::I32DivS => { func.instruction(&Instruction::I32DivS); }
                    Operator::I32DivU => { func.instruction(&Instruction::I32DivU); }
                    Operator::I32RemS => { func.instruction(&Instruction::I32RemS); }
                    Operator::I32RemU => { func.instruction(&Instruction::I32RemU); }
                    Operator::I32And => { func.instruction(&Instruction::I32And); }
                    Operator::I32Or => { func.instruction(&Instruction::I32Or); }
                    Operator::I32Xor => { func.instruction(&Instruction::I32Xor); }
                    Operator::I32Shl => { func.instruction(&Instruction::I32Shl); }
                    Operator::I32ShrS => { func.instruction(&Instruction::I32ShrS); }
                    Operator::I32ShrU => { func.instruction(&Instruction::I32ShrU); }
                    Operator::I32Eq => { func.instruction(&Instruction::I32Eq); }
                    Operator::I32Ne => { func.instruction(&Instruction::I32Ne); }
                    Operator::I32LtS => { func.instruction(&Instruction::I32LtS); }
                    Operator::I32LtU => { func.instruction(&Instruction::I32LtU); }
                    Operator::I32LeS => { func.instruction(&Instruction::I32LeS); }
                    Operator::I32LeU => { func.instruction(&Instruction::I32LeU); }
                    Operator::I32GtS => { func.instruction(&Instruction::I32GtS); }
                    Operator::I32GtU => { func.instruction(&Instruction::I32GtU); }
                    Operator::I32GeS => { func.instruction(&Instruction::I32GeS); }
                    Operator::I32GeU => { func.instruction(&Instruction::I32GeU); }
                    Operator::I32Eqz => { func.instruction(&Instruction::I32Eqz); }
                    Operator::I64Add => { func.instruction(&Instruction::I64Add); }
                    Operator::I64Sub => { func.instruction(&Instruction::I64Sub); }
                    Operator::I64Mul => { func.instruction(&Instruction::I64Mul); }
                    Operator::I64And => { func.instruction(&Instruction::I64And); }
                    Operator::I64Or => { func.instruction(&Instruction::I64Or); }
                    Operator::I64Xor => { func.instruction(&Instruction::I64Xor); }
                    Operator::I64Shl => { func.instruction(&Instruction::I64Shl); }
                    Operator::I64ShrU => { func.instruction(&Instruction::I64ShrU); }
                    Operator::I64Eq => { func.instruction(&Instruction::I64Eq); }
                    Operator::I64Ne => { func.instruction(&Instruction::I64Ne); }
                    Operator::I64LtS => { func.instruction(&Instruction::I64LtS); }
                    Operator::I64LtU => { func.instruction(&Instruction::I64LtU); }
                    Operator::I64LeS => { func.instruction(&Instruction::I64LeS); }
                    Operator::I64LeU => { func.instruction(&Instruction::I64LeU); }
                    Operator::I64GtS => { func.instruction(&Instruction::I64GtS); }
                    Operator::I64GeS => { func.instruction(&Instruction::I64GeS); }
                    Operator::I64Eqz => { func.instruction(&Instruction::I64Eqz); }
                    Operator::I32WrapI64 => { func.instruction(&Instruction::I32WrapI64); }
                    Operator::I64ExtendI32S => { func.instruction(&Instruction::I64ExtendI32S); }
                    Operator::I64ExtendI32U => { func.instruction(&Instruction::I64ExtendI32U); }
                    other => {
                        return Err(InstrumentError::Unsupported(format!("{other:?}")));
                    }
                }
            }
            code.function(&func);
        }
    }
    if has_code {
        module.section(&code);
    }
    for (id, range) in deferred_data {
        module.section(&RawSection {
            id,
            data: &wasm_bytes[range],
        });
    }

    Ok(module.finish())
}
