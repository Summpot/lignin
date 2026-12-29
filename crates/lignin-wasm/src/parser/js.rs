//! Synchronous execution of a pre-instantiated ParserLir package in JavaScript.
use super::{WasmExecState, read_tables};
use js_sys::{
    Function, Object, Reflect, Uint8Array,
    WebAssembly::{Instance, Module},
};
use lignin_base::{Diagnostic, DiagnosticCode, Digest32, LanguageId, RuleId, TextRange, TextSize};
use lignin_std::{RewriteDriver, SyntaxDriver, TemplateError, TemplateGreenArena, TemplateSigil};
use lignin_syntax::{
    BoundaryReparseResult, BoundaryReuseCtx, BoundaryTermination, HostRuntime, LigninFileTree,
    ParseBoundaryState, TreeSink, TreeSinkConfig,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::{collections::BTreeMap, rc::Rc, sync::Arc};
use wasm_bindgen::prelude::*;

// The guest imports the host's raw Wasm functions directly. JS is only
// involved when invoking the entry point, never on a token-by-token basis.
type State = RefCell<Option<Box<WasmExecState>>>;
thread_local! {static ACTIVE:State=const{RefCell::new(None)};}
macro_rules! export_host {
    ($name:ident($($arg:ident:$ty:ty),*) $(-> $ret:ty)?)=>{
        #[unsafe(no_mangle)]
        pub extern "C" fn $name($($arg:$ty),*) $(-> $ret)? {
            ACTIVE.with(|state|match state.borrow_mut().as_mut(){
                Some(st)=>st.$name($($arg),*),
                None=>Default::default()
            })
        }
    }
}
host_imports!(export_host);

struct ParserInstance {
    exports: Object,
    reset: Function,
    rules: BTreeMap<u16, String>,
    state: State,
    entry: Function,
    fuel: JsValue,
}

impl ParserInstance {
    fn new(
        bytes: &[u8],
        mut tables: super::ParserTables,
        boundary_rules: Vec<lignin_base::BoundaryRule<String>>,
    ) -> Result<Self, JsValue> {
        let rules = std::mem::take(&mut tables.rule_exports);
        for section in wasmparser::Parser::new(0).parse_all(bytes) {
            match section.map_err(|e| JsValue::from(e.to_string()))? {
                wasmparser::Payload::MemorySection(memories) => {
                    for memory in memories {
                        let memory = memory.map_err(|e| JsValue::from(e.to_string()))?;
                        if memory.memory64 || memory.maximum.is_none_or(|pages| pages > 256) {
                            return Err("unbounded language pack memory".into());
                        }
                    }
                }
                wasmparser::Payload::TableSection(tables) if tables.count() != 0 => {
                    return Err("unexpected language pack table".into());
                }
                wasmparser::Payload::StartSection { .. } => {
                    return Err("unexpected language pack start function".into());
                }
                _ => {}
            }
        }
        let state = RefCell::new(Some(Box::new(WasmExecState::new(tables, boundary_rules))));
        let host = Object::new();
        let exported = wasm_bindgen::exports();
        macro_rules! link {
            ($name:ident($($arg:ident:$ty:ty),*) $(-> $ret:ty)?) => {{
                let name = JsValue::from(stringify!($name));
                Reflect::set(&host, &name, &Reflect::get(&exported, &name)?)?;
            }};
        }
        host_imports!(link);
        let imports = Object::new();
        Reflect::set(&imports, &"lignin_host".into(), &host)?;
        let instrumented = crate::bindings::instrument_plugin(bytes, 0)?;
        let module = Module::new(&Uint8Array::from(instrumented.as_slice()))?;
        let instance = Instance::new(&module, &imports)?;
        let exports = instance.exports();
        let entry = Reflect::get(&exports, &"parse_root".into())?.dyn_into::<Function>()?;
        let fuel = Reflect::get(&exports, &crate::fuel_instrument::FUEL_EXPORT.into())?;
        let reset = Reflect::get(&exports, &"reset_parser".into())?.dyn_into::<Function>()?;
        Ok(Self {
            state,
            entry,
            fuel,
            reset,
            exports,
            rules,
        })
    }

    fn run<T>(
        &self,
        source: &str,
        rule: RuleId,
        initial: Option<&ParseBoundaryState>,
        reuse: Option<&BoundaryReuseCtx>,
        finish: impl FnOnce(&mut WasmExecState) -> T,
    ) -> Result<T, JsValue> {
        let budget = 1_000_000 + 128 * source.len() as u64;
        {
            let mut slot = self.state.borrow_mut();
            let st = slot.as_mut().ok_or("reentrant parsing")?;
            st.reset(source, budget, reuse);
            if let Some(initial) = initial {
                st.rt.prev_kind = initial.prev_kind;
                st.rt.ctx_mask = initial.ctx_mask;
                st.rt.lex_mode = initial.lex_mode.0;
                st.rt.layout_stack.extend_from_slice(&initial.layout_stack);
            }
        }
        Reflect::set(&self.fuel, &"value".into(), &(budget * 16).into())?;
        let fragment;
        let entry = if rule.0 == 0 {
            &self.entry
        } else {
            let name = self.rules.get(&rule.0).ok_or("missing parser rule")?;
            fragment = Reflect::get(&self.exports, &name.into())?.dyn_into::<Function>()?;
            self.reset.call0(&JsValue::UNDEFINED)?;
            &fragment
        };
        ACTIVE.with(|slot| {
            if slot.borrow().is_some() {
                return Err(JsValue::from("reentrant parsing"));
            }
            slot.swap(&self.state);
            let result = entry.call0(&JsValue::UNDEFINED);
            slot.swap(&self.state);
            result?;
            Ok(finish(
                self.state
                    .borrow_mut()
                    .as_mut()
                    .ok_or("missing parser state")?,
            ))
        })
    }
}

// JS objects stay on the owning Wasm thread. Snapshots retain the driver and
// its slot independently of the LanguageHost that loaded the package.
thread_local! {
    static PARSERS: RefCell<BTreeMap<u16, Rc<ParserInstance>>> = const { RefCell::new(BTreeMap::new()) };
}

pub struct JsParser {
    language: LanguageId,
    digest: Digest32,
    pub schema: BTreeMap<u16, (String, Vec<(String, usize)>)>,
    rewrite: lignin_grammar_ir::compiled::CompiledRewrite,
    asi_triggers: Vec<u16>,
    static_kinds: BTreeMap<u16, String>,
}

impl Drop for JsParser {
    fn drop(&mut self) {
        let _ = PARSERS.try_with(|parsers| parsers.borrow_mut().remove(&self.language.0));
    }
}

impl JsParser {
    pub fn new(bytes: &[u8], semantics: &lignin_std::OwnedSemFactTables) -> Result<Self, JsValue> {
        let mut tables = read_tables(bytes).map_err(JsValue::from)?;
        let rewrite = std::mem::take(&mut tables.rewrite);
        let asi_triggers = tables.asi_triggers.clone();
        let schema = std::mem::take(&mut tables.schema);
        let static_kinds = std::mem::take(&mut tables.static_kinds);
        let instance = Rc::new(ParserInstance::new(
            bytes,
            tables,
            semantics.boundary_rules.clone(),
        )?);
        let language = PARSERS.with(|parsers| {
            let mut parsers = parsers.borrow_mut();
            let first = lignin_bundled::plugin_id(0).ok_or("language IDs exhausted")?;
            let id = (first.0..=u16::MAX)
                .find(|i| !parsers.contains_key(i))
                .ok_or("language IDs exhausted")?;
            parsers.insert(id, instance);
            Ok::<_, JsValue>(LanguageId(id))
        })?;
        Ok(Self {
            language,
            digest: Digest32(Sha256::digest(bytes).into()),
            schema,
            rewrite,
            asi_triggers,
            static_kinds,
        })
    }

    fn instance(&self) -> Result<Rc<ParserInstance>, JsValue> {
        PARSERS.with(|parsers| {
            parsers
                .borrow()
                .get(&self.language.0)
                .cloned()
                .ok_or_else(|| JsValue::from("missing language instance"))
        })
    }

    pub fn parse(
        &self,
        source: &str,
        reuse: Option<&BoundaryReuseCtx>,
    ) -> Result<LigninFileTree, JsValue> {
        self.instance()?
            .run(source, RuleId(0), None, reuse, WasmExecState::finish)
    }

    pub fn text(&self, tree: &LigninFileTree) -> String {
        tree.live_root.text(|kind| self.static_token_text(kind))
    }
}

fn failed_parse(source: &str) -> LigninFileTree {
    let mut rt = HostRuntime::new();
    rt.start_node(0x0FFE, false, 0);
    rt.push_token(0x0FFD, 0, source.len() as u32, true);
    rt.finish_node();
    let built = TreeSink::build(source, &rt.events, TreeSinkConfig::simple(|_| None));
    LigninFileTree {
        live_root: built.subtree.clone(),
        erased_skeleton: built.subtree,
        skeleton_ast_ids: Arc::new(built.ast_ids),
        boundaries: Default::default(),
        diagnostics: Arc::new([Diagnostic::error(
            DiagnosticCode::PARSE_ERROR,
            "language pack execution failed",
            TextRange::empty(TextSize(0)),
        )]),
    }
}

impl RewriteDriver for JsParser {
    fn rewrite_syntax(&self) -> lignin_std::driver::RewriteSyntax<'_> {
        let meta = &self.rewrite;
        lignin_std::driver::RewriteSyntax {
            slots: &meta.slots,
            operators: &meta.operators,
            expressions: &meta.expressions,
            entries: &meta.entries,
            asi_triggers: &self.asi_triggers,
            layout: meta.layout,
        }
    }
    fn raw_tokens(&self, source: &str) -> Vec<lignin_std::RawToken> {
        let Ok(instance) = self.instance() else {
            return Vec::new();
        };
        let mut state = instance.state.borrow_mut();
        let Some(st) = state.as_mut() else {
            return Vec::new();
        };
        st.reset(source, u64::MAX, None);
        lignin_std::driver::scan_raw_tokens(source, |pos| st.raw_scan_at(pos, 0)).collect()
    }
    fn static_token_text(&self, kind: u16) -> Option<&str> {
        self.static_kinds.get(&kind).map(String::as_str)
    }
}

impl SyntaxDriver for JsParser {
    fn language_id(&self) -> LanguageId {
        self.language
    }
    fn digest(&self) -> Digest32 {
        self.digest
    }
    fn parse_file(&self, source: &str, reuse: Option<&BoundaryReuseCtx>) -> LigninFileTree {
        self.parse(source, reuse)
            .unwrap_or_else(|_| failed_parse(source))
    }
    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry: &ParseBoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryReparseResult {
        let parsed = self.instance().and_then(|instance| {
            instance.run(slice, rule_id, Some(entry), None, |st| {
                let (has_member_write, local_imports) = lignin_syntax::scan_boundary_meta(
                    &slice[..st.pos],
                    &st.rt.events,
                    &st.boundary_rules,
                );
                let exit = st.rt.snapshot_boundary_state();
                let popped = st.last_popped_col;
                (
                    st.finish_tree(false),
                    exit,
                    popped,
                    has_member_write,
                    local_imports,
                )
            })
        });
        let (tree, exit_state, popped_col, has_member_write, local_imports) = parsed
            .unwrap_or_else(|_| {
                (
                    failed_parse(slice),
                    entry.clone(),
                    None,
                    false,
                    Box::new([]),
                )
            });
        let termination = match popped_col {
            Some(body_min_col) => BoundaryTermination::LayoutDedent { body_min_col },
            None if termination == BoundaryTermination::SingleLineSuite
                && !slice.contains('\n') =>
            {
                termination
            }
            None => BoundaryTermination::ExplicitDelimiter,
        };
        BoundaryReparseResult {
            new_end: tree.live_root.text_len(),
            subtree: tree.live_root,
            ast_ids: tree.skeleton_ast_ids,
            exit_state,
            termination,
            popped_col,
            has_member_write,
            local_imports,
            diagnostics: tree.diagnostics.to_vec().into_boxed_slice(),
        }
    }

    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: Option<&TemplateSigil>,
    ) -> Result<TemplateGreenArena, TemplateError> {
        lignin_std::ast::parse_template_with(
            snippet,
            sigil,
            |k| self.static_token_text(k),
            |source| {
                let tree = self
                    .instance()
                    .and_then(|instance| {
                        instance.run(source, rule_id, None, None, WasmExecState::finish)
                    })
                    .map_err(|_| TemplateError {
                        message: "language pack rejected fragment".into(),
                    })?;
                if let Some(d) = tree.diagnostics.first() {
                    return Err(TemplateError {
                        message: d.message.clone(),
                    });
                }
                Ok(tree.live_root)
            },
        )
    }
}
