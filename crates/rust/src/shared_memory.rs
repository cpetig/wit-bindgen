//! The Rust specific part of the `shared_memory` option, see [`wit_bindgen_core::shared_memory`]
//! for the changes of the signatures and the layout.
//!
//! The crate `flat` has the types to access this layout, re-exported by the runtime crate
//! (`wasm_shm`).

use crate::interface::InterfaceGenerator;
use crate::{FnSig, RustWasm, WithOption, to_rust_ident};
use anyhow::Result;
use heck::*;
use std::fmt::Write as _;
use wit_bindgen_core::shared_memory::{EXCHANGE, SharedMemory, TypedFunction};
use wit_bindgen_core::{Source, shared_memory, uwrite, uwriteln, wit_parser::*};

/// Inherent methods of `flat::View` win over the generated accessors of records
const RESERVED_ACCESSORS: &[&str] = &["new", "len", "as_ptr", "field", "clone"];

/// Change the signatures of the functions selected by the options
pub(crate) fn apply(r#gen: &mut RustWasm, resolve: &mut Resolve, world: WorldId) -> Result<()> {
    r#gen.shared_memory = shared_memory::apply(&r#gen.opts.shared_memory, resolve, world)?;
    // share the handle type with the runtime crate
    if r#gen.shared_memory.is_some() && !r#gen.opts.with.iter().any(|(name, _)| name == EXCHANGE) {
        let path = r#gen.shared_memory_path().to_string();
        r#gen
            .opts
            .with
            .push((EXCHANGE.to_string(), WithOption::Path(path)));
    }
    Ok(())
}

/// Name of the Rust type describing the flat layout. `flat` is the path to the crate,
/// `root` the path from the current module to the root of the generated code.
fn flat_type(shm: &SharedMemory, ty: &Type, flat: &str, root: &str) -> String {
    let optional = |ty: &Option<Type>| match ty {
        Some(ty) => flat_type(shm, ty, flat, root),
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
        Type::Id(id) => match &shm.resolve.types[*id].kind {
            TypeDefKind::Type(ty) => flat_type(shm, ty, flat, root),
            TypeDefKind::List(ty) => {
                format!("{flat}::Vec<{}, u32>", flat_type(shm, ty, flat, root))
            }
            TypeDefKind::Option(ty) => {
                format!("{flat}::Option<{}>", flat_type(shm, ty, flat, root))
            }
            TypeDefKind::Result(r) => {
                format!("{flat}::Result<{}, {}>", optional(&r.ok), optional(&r.err))
            }
            TypeDefKind::Record(_) => {
                let name = shm.resolve.types[*id].name.as_ref().unwrap();
                format!(
                    "{root}flat_types::{}::{}",
                    shm.record_module(*id),
                    name.to_upper_camel_case()
                )
            }
            _ => unreachable!("rejected by check_supported"),
        },
    }
}

/// The module `flat_types`
fn records(shm: &SharedMemory, flat: &str) -> Source {
    let mut src = Source::default();
    if shm.records.is_empty() {
        return src;
    }
    let mut modules: Vec<(String, Vec<TypeId>)> = Vec::new();
    for id in shm.records.iter() {
        let module = shm.record_module(*id);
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
            record(shm, &mut src, id, flat);
        }
        uwriteln!(src, "}}");
    }
    uwriteln!(src, "}}");
    src
}

fn record(shm: &SharedMemory, src: &mut Source, id: TypeId, flat: &str) {
    let TypeDef {
        name: Some(name),
        kind: TypeDefKind::Record(record),
        ..
    } = &shm.resolve.types[id]
    else {
        unreachable!()
    };
    let name = name.to_upper_camel_case();
    let fields: Vec<(String, String)> = record
        .fields
        .iter()
        .map(|f| {
            let ty = flat_type(shm, &f.ty, flat, "super::super::");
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
        state.function(resolve, interface, func).cloned()
    }

    pub(crate) fn finish_shared_memory(&mut self) {
        if let Some(state) = &self.shared_memory {
            let flat = format!("{}::flat", self.shared_memory_path());
            let src = records(state, &flat);
            self.src.push_str(&src);
        }
    }
}

impl<'a> InterfaceGenerator<'a> {
    fn flat_type(&self, ty: &Type) -> String {
        let flat = format!("{}::flat", self.r#gen.shared_memory_path());
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        flat_type(state, ty, &flat, &self.path_to_root())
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
