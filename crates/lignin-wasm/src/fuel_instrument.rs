//! Static fuel instrumentation for untrusted WebAssembly plugins on `wasm32`.

use thiserror::Error;
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, Encode, ExportKind, GlobalType, Instruction, Module,
    RawSection, ValType,
};
use wasmparser::{Operator, Parser, Payload};

#[derive(Clone, Copy, Debug)]
pub struct FuelInstrumentConfig {
    pub fuel_budget: u64,
    /// Set this only for trusted first-party plugins that can run without fuel instrumentation.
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

pub const FUEL_EXPORT: &str = "__lignin_fuel";

fn check_bytes(idx: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    for op in [
        Instruction::GlobalGet(idx),
        Instruction::I64Const(1),
        Instruction::I64Sub,
        Instruction::GlobalSet(idx),
        Instruction::GlobalGet(idx),
        Instruction::I64Const(0),
        Instruction::I64LeS,
        Instruction::If(BlockType::Empty),
        Instruction::Unreachable,
        Instruction::End,
    ] {
        op.encode(&mut bytes);
    }
    bytes
}

impl From<wasmparser::BinaryReaderError> for InstrumentError {
    fn from(error: wasmparser::BinaryReaderError) -> Self {
        Self::Parse(error.to_string())
    }
}

fn append_item(
    module: &mut Module,
    id: u8,
    original: &[u8],
    item: &[u8],
) -> Result<(), InstrumentError> {
    let mut reader = wasmparser::BinaryReader::new(original, 0);
    let count = reader.read_var_u32()?;
    let mut data = Vec::with_capacity(original.len() + item.len() + 1);
    (count + 1).encode(&mut data);
    data.extend_from_slice(&original[reader.original_position() as usize..]);
    data.extend_from_slice(item);
    module.section(&RawSection { id, data: &data });
    Ok(())
}

/// Preserve original instruction encodings, constant expressions and section order.
/// Validation before insertion prevents an invalid input from addressing the new global.
pub fn instrument_wasm_fuel(
    wasm_bytes: &[u8],
    cfg: FuelInstrumentConfig,
) -> Result<Vec<u8>, InstrumentError> {
    if cfg.trusted_uninstrumented {
        return Ok(wasm_bytes.to_vec());
    }
    if cfg.fuel_budget > i64::MAX as u64 {
        return Err(InstrumentError::Unsupported(
            "fuel budget exceeds i64".into(),
        ));
    }
    wasmparser::Validator::new().validate_all(wasm_bytes)?;
    let mut global_count = 0;
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        match payload? {
            Payload::Version { encoding, .. } if encoding != wasmparser::Encoding::Module => {
                return Err(InstrumentError::Unsupported(
                    "expected core WebAssembly module".into(),
                ));
            }
            Payload::ImportSection(reader) => {
                for imp in reader {
                    for entry in imp? {
                        let (_, desc) = entry?;
                        if matches!(desc.ty, wasmparser::TypeRef::Global(_)) {
                            global_count += 1;
                        }
                    }
                }
            }
            Payload::GlobalSection(reader) => global_count += reader.count(),
            Payload::ExportSection(reader) => {
                for exp in reader {
                    if exp?.name == FUEL_EXPORT {
                        return Err(InstrumentError::Unsupported("reserved fuel export".into()));
                    }
                }
            }
            _ => {}
        }
    }
    let mut fuel = Vec::new();
    GlobalType {
        val_type: ValType::I64,
        mutable: true,
        shared: false,
    }
    .encode(&mut fuel);
    ConstExpr::i64_const(cfg.fuel_budget as i64).encode(&mut fuel);
    let mut export = Vec::new();
    FUEL_EXPORT.encode(&mut export);
    ExportKind::Global.encode(&mut export);
    global_count.encode(&mut export);
    let check = check_bytes(global_count);
    let mut code = CodeSection::new();
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        if let Payload::CodeSectionEntry(body) = payload? {
            let range = body.range().start as usize..body.range().end as usize;
            let mut reader = body.get_operators_reader()?;
            let mut cursor = reader.original_position() as usize;
            let mut bytes = Vec::with_capacity(range.len() + check.len());
            bytes.extend_from_slice(&wasm_bytes[range.start..cursor]);
            bytes.extend_from_slice(&check);
            while !reader.eof() {
                if matches!(reader.read()?, Operator::Loop { .. }) {
                    let end = reader.original_position() as usize;
                    bytes.extend_from_slice(&wasm_bytes[cursor..end]);
                    bytes.extend_from_slice(&check);
                    cursor = end;
                }
            }
            bytes.extend_from_slice(&wasm_bytes[cursor..range.end]);
            code.raw(&bytes);
        }
    }
    let mut module = Module::new();
    let mut emitted = false;
    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let section = payload?;
        let Some((id, range)) = section.as_section() else {
            continue;
        };
        if !emitted && (7..=12).contains(&id) {
            append_item(&mut module, 6, &[0], &fuel)?;
            emitted = true;
        }
        let raw = &wasm_bytes[range.start as usize..range.end as usize];
        match section {
            Payload::GlobalSection(_) => {
                append_item(&mut module, id, raw, &fuel)?;
                emitted = true;
            }
            Payload::ExportSection(_) => append_item(&mut module, id, raw, &export)?,
            Payload::CodeSectionStart { .. } => {
                module.section(&code);
            }
            _ => {
                module.section(&RawSection { id, data: raw });
            }
        }
    }
    let result = module.finish();
    wasmparser::Validator::new().validate_all(&result)?;
    Ok(result)
}
