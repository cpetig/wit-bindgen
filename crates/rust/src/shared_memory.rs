//! Pass values in shared memory blocks instead of copying them between linear memories.
//!
//! This is the `shared_memory` option of the generator. For the selected functions every
//! parameter containing a `list` or `string` becomes a `borrow<memory-block>`. A result
//! containing one is written into a buffer lent by the caller as the last argument, or the callee
//! returns a different block, or the required size if it doesn't fit (see `returned` in the WIT):
//!
//! ```wit
//! process: func(readings: list<reading>, limit: u32) -> list<string>;
//! // becomes
//! process: func(readings: borrow<memory-block>, limit: u32,
//!     result-buffer: borrow<memory-block>) -> returned;
//! ```
//!
//! The component model doesn't have a canonical option for this (yet), so [`apply`] changes the
//! signatures in the `Resolve` before anything gets generated. As a consequence the type of the
//! component changes: both sides have to select the same functions, otherwise they don't compose.
//!
//! Inside of a block values are laid out as by the canonical ABI (with 32 bit pointers), except
//! that the pointers of lists and strings are relative to their own position. The crate `flat`
//! has the types to access this layout, re-exported by the runtime crate (`wasm_shm`).

use crate::interface::InterfaceGenerator;
use crate::{FnSig, RustWasm, WithOption, to_rust_ident};
use anyhow::{Result, anyhow, bail};
use heck::*;
use indexmap::IndexSet;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use wit_bindgen_core::{Source, dealias, uwrite, uwriteln, wit_parser::*};

/// The host interface providing `memory-block`
const EXCHANGE: &str = "test:shm/exchange";
const BLOCK: &str = "memory-block";
const RETURNED: &str = "returned";
/// Inherent methods of `flat::View` win over the generated accessors of records
const RESERVED_ACCESSORS: &[&str] = &["new", "len", "as_ptr", "field", "clone"];

/// Original types of a function which uses shared memory
#[derive(Clone)]
pub(crate) struct TypedFunction {
    /// `Some` for each parameter passed in a memory block (without the result buffer)
    params: Vec<Option<Type>>,
    result: Option<Type>,
}

pub(crate) struct SharedMemory {
    /// by interface and function name
    funcs: HashMap<(String, String), TypedFunction>,
    /// unmodified copy, the types above refer to it
    resolve: Resolve,
    /// records which need a flat counterpart
    records: IndexSet<TypeId>,
}

/// Change the signatures of the functions selected by the options
pub(crate) fn apply(r#gen: &mut RustWasm, resolve: &mut Resolve, world: WorldId) -> Result<()> {
    let filters = r#gen.opts.shared_memory.clone();
    if filters.is_empty() {
        return Ok(());
    }
    let exchange = resolve
        .interfaces
        .iter()
        .map(|(id, _)| id)
        .find(|id| resolve.id_of(*id).as_deref() == Some(EXCHANGE))
        .ok_or_else(|| {
            anyhow!(
                "the `shared_memory` option needs the interface `{EXCHANGE}`, \
                 add its package to the WIT dependencies"
            )
        })?;
    let find = |name: &str| {
        let types = &resolve.interfaces[exchange].types;
        (types.get(name).copied()).ok_or_else(|| anyhow!("`{EXCHANGE}` doesn't define `{name}`"))
    };
    let (block, returned) = (find(BLOCK)?, find(RETURNED)?);

    let mut state = SharedMemory {
        funcs: HashMap::new(),
        resolve: resolve.clone(),
        records: IndexSet::new(),
    };
    let mut used = HashSet::new();
    let mut selects = |interface: &str, func: &str| {
        let full = format!("{interface}#{func}");
        let mut selected = false;
        for (i, filter) in filters.iter().enumerate() {
            if filter == "all" || filter == interface || *filter == full {
                used.insert(i);
                selected = true;
            }
        }
        selected
    };

    let items: Vec<(WorldKey, InterfaceId)> = {
        let world = &resolve.worlds[world];
        let mut seen = HashSet::new();
        (world.imports.iter().chain(world.exports.iter()))
            .filter_map(|(key, item)| match item {
                WorldItem::Interface { id, .. } => Some((key.clone(), *id)),
                WorldItem::Function(_) | WorldItem::Type { .. } => None,
            })
            // an interface can be both imported and exported
            .filter(|(_, id)| *id != exchange && seen.insert(*id))
            .collect()
    };
    let mut changed = HashSet::new();
    for (key, id) in items {
        let interface = resolve.name_world_key(&key);
        let names: Vec<String> = resolve.interfaces[id].functions.keys().cloned().collect();
        for name in names {
            if !selects(&interface, &name) {
                continue;
            }
            let func = &state.resolve.interfaces[id].functions[&name];
            let typed = state
                .typed_function(func)
                .map_err(|e| e.context(format!("`{interface}#{name}` can't use shared memory")))?;
            let Some(typed) = typed else { continue };
            for ty in typed.params.iter().chain([&typed.result]).flatten() {
                collect_records(&state.resolve, ty, &mut state.records);
            }
            let block = import_type(resolve, id, BLOCK, block)?;
            let returned = match typed.result {
                Some(_) => Some(import_type(resolve, id, RETURNED, returned)?),
                None => None,
            };
            rewrite(resolve, id, &name, &typed, block, returned);
            changed.insert(id);
            state.funcs.insert((interface.clone(), name), typed);
        }
    }
    if let Some(i) = (0..filters.len()).find(|i| !used.contains(i)) {
        bail!(
            "unused `shared_memory` selector `{}`: no interface or function of this world matches \
             (functions directly inside of a world are not supported)",
            filters[i]
        );
    }
    if state.funcs.is_empty() {
        return Ok(());
    }

    // The changed interfaces refer to the exchange, so it has to be imported before them. This
    // applies to all worlds, not just the current one, to keep `resolve` valid.
    let key = WorldKey::Interface(exchange);
    for (_, world) in resolve.worlds.iter_mut() {
        let affected = (world.imports.values().chain(world.exports.values()))
            .any(|item| matches!(item, WorldItem::Interface { id, .. } if changed.contains(id)));
        if affected && !world.imports.contains_key(&key) {
            let item = WorldItem::Interface {
                id: exchange,
                stability: Default::default(),
                external_id: None,
                docs: Default::default(),
                span: Default::default(),
            };
            world.imports.shift_insert(0, key.clone(), item);
        }
    }
    // share the handle type with the runtime crate
    if !r#gen.opts.with.iter().any(|(name, _)| name == EXCHANGE) {
        let path = r#gen.shared_memory_path().to_string();
        r#gen
            .opts
            .with
            .push((EXCHANGE.to_string(), WithOption::Path(path)));
    }
    r#gen.shared_memory = Some(state);
    Ok(())
}

/// The equivalent of `use test:shm/exchange.{name}`
fn import_type(
    resolve: &mut Resolve,
    interface: InterfaceId,
    name: &str,
    original: TypeId,
) -> Result<TypeId> {
    if let Some(id) = resolve.interfaces[interface].types.get(name) {
        if dealias(resolve, *id) != original {
            bail!("the interface already defines a different type named `{name}`");
        }
        return Ok(*id);
    }
    let id = resolve.types.alloc(TypeDef {
        name: Some(name.to_string()),
        owner: TypeOwner::Interface(interface),
        ..anonymous(TypeDefKind::Type(Type::Id(original)))
    });
    let types = &mut resolve.interfaces[interface].types;
    types.insert(name.to_string(), id);
    Ok(id)
}

fn anonymous(kind: TypeDefKind) -> TypeDef {
    TypeDef {
        name: None,
        kind,
        owner: TypeOwner::None,
        docs: Default::default(),
        stability: Default::default(),
        span: Default::default(),
        external_id: None,
    }
}

fn rewrite(
    resolve: &mut Resolve,
    interface: InterfaceId,
    name: &str,
    typed: &TypedFunction,
    block: TypeId,
    returned: Option<TypeId>,
) {
    let borrow = TypeDefKind::Handle(Handle::Borrow(block));
    let borrow = Type::Id(resolve.types.alloc(anonymous(borrow)));

    let func = &mut resolve.interfaces[interface].functions[name];
    for (param, ty) in func.params.iter_mut().zip(&typed.params) {
        if ty.is_some() {
            param.ty = borrow;
        }
    }
    if let Some(returned) = returned {
        let mut name = "result-buffer".to_string();
        while func.params.iter().any(|p| p.name == name) {
            name.push_str("-out");
        }
        func.params.push(Param {
            name,
            ty: borrow,
            span: Default::default(),
        });
        func.result = Some(Type::Id(returned));
    }
}

/// Does lowering this type need dynamic memory in the receiver?
fn needs_memory(resolve: &Resolve, ty: &Type) -> bool {
    let id = match ty {
        Type::String => return true,
        Type::Id(id) => *id,
        _ => return false,
    };
    let any = |ty: &Option<Type>| ty.as_ref().is_some_and(|ty| needs_memory(resolve, ty));
    match &resolve.types[id].kind {
        TypeDefKind::List(_) | TypeDefKind::Map(..) => true,
        TypeDefKind::Type(ty) | TypeDefKind::Option(ty) | TypeDefKind::FixedLengthList(ty, _) => {
            needs_memory(resolve, ty)
        }
        TypeDefKind::Future(ty) | TypeDefKind::Stream(ty) => any(ty),
        TypeDefKind::Result(r) => any(&r.ok) || any(&r.err),
        TypeDefKind::Record(r) => r.fields.iter().any(|f| needs_memory(resolve, &f.ty)),
        TypeDefKind::Tuple(t) => t.types.iter().any(|ty| needs_memory(resolve, ty)),
        TypeDefKind::Variant(v) => v.cases.iter().any(|c| any(&c.ty)),
        TypeDefKind::Resource
        | TypeDefKind::Handle(_)
        | TypeDefKind::Flags(_)
        | TypeDefKind::Enum(_)
        | TypeDefKind::Unknown => false,
    }
}

/// Is there a flat representation of this type?
fn check_supported(resolve: &Resolve, ty: &Type) -> Result<()> {
    let id = match ty {
        Type::ErrorContext => {
            bail!("`error-context` is a handle, which only one component can use")
        }
        Type::Id(id) => *id,
        _ => return Ok(()),
    };
    match &resolve.types[id].kind {
        TypeDefKind::Type(ty) | TypeDefKind::List(ty) | TypeDefKind::Option(ty) => {
            check_supported(resolve, ty)
        }
        TypeDefKind::Result(r) => [&r.ok, &r.err]
            .into_iter()
            .flatten()
            .try_for_each(|ty| check_supported(resolve, ty)),
        TypeDefKind::Record(r) => {
            if r.fields.len() > 32 {
                bail!("records with more than 32 fields are not implemented");
            }
            r.fields.iter().try_for_each(|f| {
                check_supported(resolve, &f.ty)
                    .map_err(|e| e.context(format!("field `{}`", f.name)))
            })
        }
        // The index of a handle is only valid in the table of one component. The host would have
        // to know the type of the contents to transfer it.
        kind @ (TypeDefKind::Handle(_) | TypeDefKind::Future(_) | TypeDefKind::Stream(_)) => bail!(
            "`{}` inside of shared memory: handles can't be transferred without the host",
            kind.as_str()
        ),
        kind => bail!(
            "`{}` has no flat representation (not implemented)",
            kind.as_str()
        ),
    }
}

fn collect_records(resolve: &Resolve, ty: &Type, records: &mut IndexSet<TypeId>) {
    let Type::Id(id) = ty else { return };
    match &resolve.types[*id].kind {
        TypeDefKind::Type(ty) | TypeDefKind::List(ty) | TypeDefKind::Option(ty) => {
            collect_records(resolve, ty, records)
        }
        TypeDefKind::Result(r) => [&r.ok, &r.err]
            .into_iter()
            .flatten()
            .for_each(|ty| collect_records(resolve, ty, records)),
        TypeDefKind::Record(r) => {
            if records.insert(*id) {
                for field in r.fields.iter() {
                    collect_records(resolve, &field.ty, records);
                }
            }
        }
        _ => {}
    }
}

impl SharedMemory {
    /// `None` if there is nothing to pass in shared memory
    fn typed_function(&self, func: &Function) -> Result<Option<TypedFunction>> {
        let to_block = |ty: &Type| -> Result<Option<Type>> {
            if !needs_memory(&self.resolve, ty) {
                return Ok(None);
            }
            check_supported(&self.resolve, ty)?;
            Ok(Some(*ty))
        };
        let mut params = Vec::new();
        for param in func.params.iter() {
            let ty = to_block(&param.ty)
                .map_err(|e| e.context(format!("parameter `{}`", param.name)))?;
            params.push(ty);
        }
        let result = match &func.result {
            Some(ty) => to_block(ty).map_err(|e| e.context("result"))?,
            None => None,
        };
        if result.is_none() && params.iter().all(|p| p.is_none()) {
            return Ok(None);
        }
        match func.kind {
            FunctionKind::Freestanding
            | FunctionKind::AsyncFreestanding
            | FunctionKind::Method(_)
            | FunctionKind::AsyncMethod(_)
            | FunctionKind::Static(_)
            | FunctionKind::AsyncStatic(_) => {}
            _ => bail!("constructors, getters and setters are not implemented"),
        }
        Ok(Some(TypedFunction { params, result }))
    }

    /// Name of the Rust type describing the flat layout. `flat` is the path to the crate,
    /// `root` the path from the current module to the root of the generated code.
    fn flat_type(&self, ty: &Type, flat: &str, root: &str) -> String {
        let optional = |ty: &Option<Type>| match ty {
            Some(ty) => self.flat_type(ty, flat, root),
            None => "()".to_string(),
        };
        match ty {
            Type::Bool => "bool".into(),
            Type::U8 => "u8".into(),
            Type::U16 => "u16".into(),
            Type::U32 => "u32".into(),
            Type::U64 => "u64".into(),
            Type::S8 => "i8".into(),
            Type::S16 => "i16".into(),
            Type::S32 => "i32".into(),
            Type::S64 => "i64".into(),
            Type::F32 => "f32".into(),
            Type::F64 => "f64".into(),
            Type::Char => "char".into(),
            Type::String => format!("{flat}::String<u32>"),
            Type::ErrorContext => unreachable!("rejected by check_supported"),
            Type::Id(id) => match &self.resolve.types[*id].kind {
                TypeDefKind::Type(ty) => self.flat_type(ty, flat, root),
                TypeDefKind::List(ty) => {
                    format!("{flat}::Vec<{}, u32>", self.flat_type(ty, flat, root))
                }
                TypeDefKind::Option(ty) => {
                    format!("{flat}::Option<{}>", self.flat_type(ty, flat, root))
                }
                TypeDefKind::Result(r) => {
                    format!("{flat}::Result<{}, {}>", optional(&r.ok), optional(&r.err))
                }
                TypeDefKind::Record(_) => {
                    let name = self.resolve.types[*id].name.as_ref().unwrap();
                    format!(
                        "{root}flat_types::{}::{}",
                        self.record_module(*id),
                        name.to_upper_camel_case()
                    )
                }
                _ => unreachable!("rejected by check_supported"),
            },
        }
    }

    fn record_module(&self, id: TypeId) -> String {
        let name = match self.resolve.types[id].owner {
            TypeOwner::Interface(id) => {
                let interface = &self.resolve.interfaces[id];
                match self.resolve.id_of(id) {
                    Some(name) => name,
                    // inline interfaces of a world
                    None => interface.name.clone().unwrap_or_else(|| {
                        let key = self.resolve.worlds.iter().find_map(|(_, w)| {
                            let mut items = w.imports.iter().chain(w.exports.iter());
                            items.find_map(|(key, item)| match (key, item) {
                                (WorldKey::Name(n), WorldItem::Interface { id: i, .. })
                                    if *i == id =>
                                {
                                    Some(n.clone())
                                }
                                _ => None,
                            })
                        });
                        key.expect("interface is part of a world")
                    }),
                }
            }
            TypeOwner::World(id) => self.resolve.worlds[id].name.clone(),
            TypeOwner::None => unreachable!("records have an owner"),
        };
        // the separators `:/@.` become underscores as well
        name.to_snake_case()
    }

    /// The module `flat_types`
    fn records(&self, flat: &str) -> Source {
        let mut src = Source::default();
        if self.records.is_empty() {
            return src;
        }
        let mut modules: Vec<(String, Vec<TypeId>)> = Vec::new();
        for id in self.records.iter() {
            let module = self.record_module(*id);
            match modules.iter_mut().find(|(name, _)| *name == module) {
                Some((_, ids)) => ids.push(*id),
                None => modules.push((module, vec![*id])),
            }
        }
        uwriteln!(src, "/// Layout of records inside of shared memory");
        uwriteln!(src, "#[allow(dead_code, clippy::all)]");
        uwriteln!(src, "pub mod flat_types {{");
        for (module, ids) in modules {
            uwriteln!(src, "pub mod {module} {{");
            for id in ids {
                self.record(&mut src, id, flat);
            }
            uwriteln!(src, "}}");
        }
        uwriteln!(src, "}}");
        src
    }

    fn record(&self, src: &mut Source, id: TypeId, flat: &str) {
        let TypeDef {
            name: Some(name),
            kind: TypeDefKind::Record(record),
            ..
        } = &self.resolve.types[id]
        else {
            unreachable!()
        };
        let name = name.to_upper_camel_case();
        let fields: Vec<(String, String)> = record
            .fields
            .iter()
            .map(|f| {
                let ty = self.flat_type(&f.ty, flat, "super::super::");
                (to_rust_ident(&f.name), ty)
            })
            .collect();

        uwriteln!(src, "#[derive(Clone, Copy)]\n#[repr(C)]");
        uwriteln!(src, "pub struct {name} {{");
        for (field, ty) in fields.iter() {
            uwriteln!(src, "{field}: {ty},");
        }
        uwriteln!(src, "}}");

        let accessor = |field: &str| {
            let suffix = if RESERVED_ACCESSORS.contains(&field) {
                "_"
            } else {
                ""
            };
            format!("fn {field}{suffix}(&self)")
        };
        uwriteln!(src, "/// Read the fields in place");
        uwriteln!(src, "pub trait {name}View<'a> {{");
        for (field, ty) in fields.iter() {
            uwriteln!(src, "{} -> {flat}::View<'a, {ty}>;", accessor(field));
        }
        uwriteln!(src, "}}");
        uwriteln!(
            src,
            "impl<'a> {name}View<'a> for {flat}::View<'a, {name}> {{"
        );
        for (field, ty) in fields.iter() {
            uwriteln!(
                src,
                "{} -> {flat}::View<'a, {ty}> {{
                    self.field(::core::mem::offset_of!({name}, {field}))
                }}",
                accessor(field)
            );
        }
        uwriteln!(src, "}}");

        let setter = |field: &str, ty: &str| {
            format!(
                "fn set_{}<'s>(
                    &'s mut self,
                    f: impl FnOnce({flat}::Creator<'s, {ty}>)
                        -> ::core::result::Result<{flat}::View<'s, {ty}>, {flat}::Error>,
                ) -> ::core::result::Result<(), {flat}::Error>",
                field.trim_end_matches('_')
            )
        };
        let finish = format!(
            "fn finish(self) -> ::core::result::Result<{flat}::View<'a, {name}>, {flat}::Error>"
        );
        uwriteln!(src, "/// Write the fields in place, each of them once");
        uwriteln!(src, "pub trait {name}Creator<'a>: Sized {{");
        for (field, ty) in fields.iter() {
            uwriteln!(src, "{};", setter(field, ty));
        }
        uwriteln!(src, "{finish};\n}}");
        uwriteln!(
            src,
            "impl<'a> {name}Creator<'a> for {flat}::Creator<'a, {name}> {{"
        );
        for (i, (field, ty)) in fields.iter().enumerate() {
            uwriteln!(
                src,
                "{} {{
                    self.field({i}, ::core::mem::offset_of!({name}, {field}), f)
                }}",
                setter(field, ty)
            );
        }
        uwriteln!(
            src,
            "{finish} {{ self.finish_fields({}) }}\n}}",
            fields.len()
        );
    }
}

/// Name of the function between the canonical ABI and the typed one
pub(crate) fn wire_name(func: &Function) -> String {
    format!(
        "__shared_memory_{}",
        func.name.to_snake_case().replace('.', "_")
    )
}

impl RustWasm {
    pub(crate) fn shared_memory_path(&self) -> &str {
        self.opts
            .shared_memory_path
            .as_deref()
            .unwrap_or("wasm_shm")
    }

    pub(crate) fn typed_function(
        &self,
        resolve: &Resolve,
        interface: Option<&WorldKey>,
        func: &Function,
    ) -> Option<TypedFunction> {
        let state = self.shared_memory.as_ref()?;
        let interface = resolve.name_world_key(interface?);
        state.funcs.get(&(interface, func.name.clone())).cloned()
    }

    pub(crate) fn finish_shared_memory(&mut self) {
        if let Some(state) = &self.shared_memory {
            let flat = format!("{}::flat", self.shared_memory_path());
            let src = state.records(&flat);
            self.src.push_str(&src);
        }
    }
}

impl<'a> InterfaceGenerator<'a> {
    fn flat_type(&self, ty: &Type) -> String {
        let flat = format!("{}::flat", self.r#gen.shared_memory_path());
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        state.flat_type(ty, &flat, &self.path_to_root())
    }

    /// Print into a separate string
    fn capture(&mut self, f: impl FnOnce(&mut Self)) -> String {
        let prev = std::mem::take(&mut self.src);
        f(self);
        std::mem::replace(&mut self.src, prev).to_string()
    }

    /// The function visible to the user, it calls the one named `wire_name`
    pub(crate) fn print_shared_memory_import(
        &mut self,
        func: &Function,
        typed: &TypedFunction,
        sig: &FnSig,
    ) {
        let shm = self.r#gen.shared_memory_path().to_string();
        let name = to_rust_ident(func.item_name());
        let wire = wire_name(func);
        let async_ = if sig.async_ { "async " } else { "" };
        let await_ = if sig.async_ { ".await" } else { "" };

        self.rustdoc(&func.docs);
        uwrite!(self.src, "pub {async_}fn {name}(");
        let mut args = Vec::new();
        let mut buffer = String::new();
        for (i, param) in func.params.iter().enumerate() {
            if i == 0 && sig.self_is_first_param {
                self.src.push_str("&self,");
                continue;
            }
            let ident = to_rust_ident(&param.name);
            match typed.params.get(i) {
                Some(Some(ty)) => {
                    let ty = self.flat_type(ty);
                    uwrite!(self.src, "{ident}: &{shm}::Block<{ty}>,");
                    args.push(format!("{ident}.as_memory_block()"));
                }
                Some(None) => {
                    let ty = self.capture(|me| me.print_param_type(&param.ty, sig.async_));
                    uwrite!(self.src, "{ident}: {ty},");
                    args.push(ident);
                }
                // the additional parameter for the result
                None => {
                    uwrite!(self.src, "{ident}: &mut {shm}::Buffer,");
                    args.push(format!("{ident}.as_memory_block()"));
                    buffer = ident;
                }
            }
        }
        self.src.push_str(") -> ");
        let path = match func.kind {
            _ if sig.self_is_first_param => "self.",
            FunctionKind::Static(_) | FunctionKind::AsyncStatic(_) => "Self::",
            _ => "",
        };
        let call = format!("{path}{wire}({}){await_}", args.join(", "));
        match &typed.result {
            Some(ty) => {
                let ty = self.flat_type(ty);
                uwriteln!(
                    self.src,
                    "::core::result::Result<{shm}::Block<{ty}>, {shm}::CallError> {{
                        let returned__ = {call};
                        {buffer}.receive(returned__)
                    }}"
                );
            }
            None => {
                self.print_result_type(&func.result);
                uwriteln!(self.src, "{{ {call} }}");
            }
        }
    }

    /// Method of the `Guest` trait, without the final semicolon
    pub(crate) fn print_shared_memory_export(
        &mut self,
        func: &Function,
        typed: &TypedFunction,
        sig: &FnSig,
    ) {
        let shm = self.r#gen.shared_memory_path().to_string();
        let name = to_rust_ident(func.item_name());
        let async_ = if sig.async_ { "async " } else { "" };

        self.rustdoc(&func.docs);
        self.src.push_str("#[allow(async_fn_in_trait)]\n");
        uwrite!(self.src, "{async_}fn {name}(");
        for (i, param) in func.params.iter().enumerate() {
            if i == 0 && sig.self_is_first_param {
                self.src.push_str("&self,");
                continue;
            }
            let ident = to_rust_ident(&param.name);
            let ty = match typed.params.get(i) {
                Some(Some(ty)) => format!("{shm}::Input<'_, {}>", self.flat_type(ty)),
                Some(None) => self.capture(|me| me.print_param_type(&param.ty, true)),
                None => {
                    let ty = self.flat_type(typed.result.as_ref().unwrap());
                    format!("{shm}::Output<'_, {ty}>")
                }
            };
            uwrite!(self.src, "{ident}: {ty},");
        }
        self.src.push_str(") -> ");
        match &typed.result {
            Some(ty) => {
                let ty = self.flat_type(ty);
                uwrite!(
                    self.src,
                    "::core::result::Result<{shm}::Reply<{ty}>, {shm}::CallError>"
                );
            }
            None => self.print_result_type(&func.result),
        }
    }

    /// The function called by the canonical ABI code: wrap the blocks, call the `Guest` trait
    pub(crate) fn print_shared_memory_glue(
        &mut self,
        func: &Function,
        typed: &TypedFunction,
        trait_name: &str,
        sig: &FnSig,
    ) {
        let shm = self.r#gen.shared_memory_path().to_string();
        let async_ = if sig.async_ { "async " } else { "" };
        let await_ = if sig.async_ { ".await" } else { "" };

        uwrite!(
            self.src,
            "#[doc(hidden)]
            #[allow(non_snake_case)]
            {async_}fn {}<T_: {trait_name}>(",
            wire_name(func)
        );
        let mut args = Vec::new();
        for (i, param) in func.params.iter().enumerate() {
            if i == 0 && sig.self_is_first_param {
                self.src.push_str("self_: &T_,");
                args.push("self_".to_string());
                continue;
            }
            let ident = to_rust_ident(&param.name);
            let ty = self.capture(|me| me.print_param_type(&param.ty, true));
            uwrite!(self.src, "{ident}: {ty},");
            match typed.params.get(i) {
                Some(Some(_)) => args.push(format!("{shm}::Input::new({ident})")),
                Some(None) => args.push(ident),
                None => args.push(format!("{shm}::Output::new({ident})")),
            }
        }
        self.src.push_str(") -> ");
        self.print_result_type(&func.result);
        let call = format!(
            "T_::{}({}){await_}",
            to_rust_ident(func.item_name()),
            args.join(", ")
        );
        if typed.result.is_some() {
            // errors of the interface are part of the result, so this is a bug (or a lack of
            // resources) as in the copying case
            uwriteln!(
                self.src,
                "{{
                    match {call} {{
                        Ok(reply) => reply.into_returned(),
                        Err(e) => panic!(\"creating the result of `{}`: {{e}}\"),
                    }}
                }}",
                func.name
            );
        } else {
            uwriteln!(self.src, "{{ {call} }}");
        }
    }
}
