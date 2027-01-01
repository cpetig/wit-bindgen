//! The Rust specific part of the `shared_memory` option, see [`wit_bindgen_core::shared_memory`]
//! for the changes of the signatures and the layout.
//!
//! The crate `flat` has the types to access this layout, re-exported by the runtime crate
//! (`wasm_shm`).

use crate::interface::InterfaceGenerator;
use crate::{
    ConstructorReturnType, FnSig, RustWasm, WithOption, classify_constructor_return_type,
    to_rust_ident,
};
use anyhow::Result;
use heck::*;
use std::fmt::Write as _;
use wit_bindgen_core::shared_memory::{EXCHANGE, LeasedType, SharedMemory, TypedFunction};
use wit_bindgen_core::{Source, shared_memory, uwrite, uwriteln, wit_parser::*};

/// Formats before writing: `Source` removes spaces at the start of each piece with several lines
macro_rules! lines {
    ($src:expr, $($arg:tt)*) => {{
        $src.push_str(&format!($($arg)*));
        $src.push_str("\n");
    }};
}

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
            TypeDefKind::FixedLengthList(ty, count) => {
                format!("[{}; {count}]", flat_type(shm, ty, flat, root))
            }
            TypeDefKind::Option(ty) => {
                format!("{flat}::Option<{}>", flat_type(shm, ty, flat, root))
            }
            TypeDefKind::Result(r) => {
                format!("{flat}::Result<{}, {}>", optional(&r.ok), optional(&r.err))
            }
            TypeDefKind::Tuple(t) => {
                let types: Vec<_> = (t.types.iter())
                    .map(|ty| flat_type(shm, ty, flat, root))
                    .collect();
                format!("{flat}::Tuple{}<{}>", types.len(), types.join(", "))
            }
            TypeDefKind::Record(_)
            | TypeDefKind::Variant(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Flags(_) => {
                let name = shm.resolve.types[*id].name.as_ref().unwrap();
                format!(
                    "{root}flat_types::{}::{}",
                    shm.module(*id),
                    name.to_upper_camel_case()
                )
            }
            _ => unreachable!("rejected by check_supported"),
        },
    }
}

/// The module `flat_types`
fn named_types(shm: &SharedMemory, flat: &str) -> Source {
    let mut src = Source::default();
    if shm.named.is_empty() {
        return src;
    }
    let mut modules: Vec<(String, Vec<TypeId>)> = Vec::new();
    for id in shm.named.iter() {
        let module = shm.module(*id);
        match modules.iter_mut().find(|(name, _)| *name == module) {
            Some((_, ids)) => ids.push(*id),
            None => modules.push((module, vec![*id])),
        }
    }
    uwriteln!(src, "/// Layout of types inside of shared memory");
    uwriteln!(src, "#[allow(dead_code, clippy::all)]");
    uwriteln!(src, "pub mod flat_types {{");
    for (module, ids) in modules {
        uwriteln!(src, "pub mod {module} {{");
        for id in ids {
            match &shm.resolve.types[id].kind {
                TypeDefKind::Record(r) => record(shm, &mut src, id, r, flat),
                TypeDefKind::Variant(v) => variant(shm, &mut src, id, v, flat),
                TypeDefKind::Enum(e) => enum_(shm, &mut src, id, e, flat),
                TypeDefKind::Flags(f) => flags(shm, &mut src, id, f, flat),
                _ => unreachable!("not a named type"),
            }
        }
        uwriteln!(src, "}}");
    }
    uwriteln!(src, "}}");
    src
}

fn type_name(shm: &SharedMemory, id: TypeId) -> String {
    let name = shm.resolve.types[id].name.as_ref();
    name.unwrap().to_upper_camel_case()
}

fn assert_layout(shm: &SharedMemory, src: &mut Source, id: TypeId, name: &str) {
    let (size, align) = shm.size_align(&Type::Id(id));
    uwriteln!(
        src,
        "const _: () = assert!(::core::mem::size_of::<{name}>() == {size}
            && ::core::mem::align_of::<{name}>() == {align});"
    );
}

/// Rust type of the number identifying a case, or containing the flags
fn tag_type(shm: &SharedMemory, id: TypeId) -> &'static str {
    match shm.tag_size(id) {
        1 => "u8",
        2 => "u16",
        _ => "u32",
    }
}

fn enum_(shm: &SharedMemory, src: &mut Source, id: TypeId, e: &Enum, flat: &str) {
    let (name, raw) = (type_name(shm, id), tag_type(shm, id));
    let cases: Vec<String> = (e.cases.iter())
        .map(|c| c.name.to_upper_camel_case())
        .collect();
    lines!(
        src,
        "#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr({raw})]
        pub enum {name} {{ {} }}
        impl {flat}::Scalar for {name} {{
            type Raw = {raw};
            fn from_raw(raw: u32) -> ::core::option::Option<Self> {{
                const CASES: &[{name}] = &[{}];
                CASES.get(raw as usize).copied()
            }}
            fn into_raw(self) -> u32 {{ self as u32 }}
            const SCHEMA: &'static [u8] = &{:?};
        }}",
        cases.join(", "),
        cases
            .iter()
            .map(|c| format!("{name}::{c}"))
            .collect::<Vec<_>>()
            .join(", "),
        shm.schema(&Type::Id(id)),
    );
    assert_layout(shm, src, id, &name);
}

fn flags(shm: &SharedMemory, src: &mut Source, id: TypeId, f: &Flags, flat: &str) {
    let (name, raw) = (type_name(shm, id), tag_type(shm, id));
    let all = (1u64 << f.flags.len()) - 1;
    lines!(
        src,
        "#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        #[repr(transparent)]
        pub struct {name}({raw});
        impl {name} {{"
    );
    for (i, flag) in f.flags.iter().enumerate() {
        let flag = flag.name.to_shouty_snake_case();
        lines!(src, "pub const {flag}: Self = Self(1 << {i});");
    }
    lines!(
        src,
        "pub const fn empty() -> Self {{ Self(0) }}
            pub const fn contains(self, other: Self) -> bool {{ self.0 & other.0 == other.0 }}
            pub const fn bits(self) -> {raw} {{ self.0 }}
        }}
        impl ::core::ops::BitOr for {name} {{
            type Output = Self;
            fn bitor(self, other: Self) -> Self {{ Self(self.0 | other.0) }}
        }}
        impl {flat}::Scalar for {name} {{
            type Raw = {raw};
            fn from_raw(raw: u32) -> ::core::option::Option<Self> {{
                (raw & !{all:#x} == 0).then_some(Self(raw as {raw}))
            }}
            fn into_raw(self) -> u32 {{ self.0 as u32 }}
            const SCHEMA: &'static [u8] = &{:?};
        }}",
        shm.schema(&Type::Id(id))
    );
    assert_layout(shm, src, id, &name);
}

/// The method describing this type for the host
fn schema(shm: &SharedMemory, id: TypeId, flat: &str) -> String {
    format!(
        "fn schema(out: &mut {flat}::schema::Bytes) {{ out.extend({:?}); }}",
        shm.schema(&Type::Id(id))
    )
}

fn variant(shm: &SharedMemory, src: &mut Source, id: TypeId, v: &Variant, flat: &str) {
    let (name, tag) = (type_name(shm, id), tag_type(shm, id));
    // the case, its name as a type, and the type of the payload
    let cases: Vec<(&Case, String, String)> = (v.cases.iter())
        .map(|c| {
            let ty = match &c.ty {
                Some(ty) => flat_type(shm, ty, flat, "super::super::"),
                None => "()".to_string(),
            };
            (c, c.name.to_upper_camel_case(), ty)
        })
        .collect();
    let payload = format!("::core::mem::offset_of!({name}, payload)");

    lines!(
        src,
        "#[derive(Clone, Copy)]\n#[repr(C)]\npub union {name}Payload {{"
    );
    for (i, (_, _, ty)) in cases.iter().enumerate() {
        lines!(src, "case{i}: {ty},");
    }
    lines!(
        src,
        "}}
        #[derive(Clone, Copy)]
        #[repr(C)]
        pub struct {name} {{ discriminant: {tag}, payload: {name}Payload }}
        impl {flat}::Flat for {name} {{
            fn check(view: {flat}::View<'_, Self>, checker: &mut {flat}::Checker) -> bool {{
                match view.discriminant::<{tag}>() {{"
    );
    for (i, (_, _, ty)) in cases.iter().enumerate() {
        lines!(src, "{i} => checker.nested(view.field::<{ty}>({payload})),");
    }
    lines!(src, "_ => false,\n}}\n}}");
    lines!(src, "{}\n}}", schema(shm, id, flat));
    assert_layout(shm, src, id, &name);

    let has_payload = v.cases.iter().any(|c| c.ty.is_some());
    let lifetime = if has_payload { "<'a>" } else { "" };
    lines!(
        src,
        "/// The case of a [`{name}`] and its contents\npub enum {name}Case{lifetime} {{"
    );
    for (case, rust, ty) in cases.iter() {
        match case.ty {
            Some(_) => lines!(src, "{rust}({flat}::View<'a, {ty}>),"),
            None => lines!(src, "{rust},"),
        }
    }
    lines!(
        src,
        "}}
        pub trait {name}View<'a> {{
            /// Read the value in place, panics if it isn't valid
            fn get(&self) -> {name}Case{lifetime};
        }}
        impl<'a> {name}View<'a> for {flat}::View<'a, {name}> {{
            fn get(&self) -> {name}Case{lifetime} {{
                match self.discriminant::<{tag}>() {{"
    );
    for (i, (case, rust, _)) in cases.iter().enumerate() {
        match case.ty {
            Some(_) => lines!(src, "{i} => {name}Case::{rust}(self.field({payload})),"),
            None => lines!(src, "{i} => {name}Case::{rust},"),
        }
    }
    lines!(src, "_ => panic!(\"invalid discriminant\"),\n}}\n}}\n}}");

    let signature = |case: &Case, ty: &str| {
        let f = match case.ty {
            Some(_) => format!(
                ", f: impl for<'s> FnOnce({flat}::Creator<'s, {ty}>)
                    -> ::core::result::Result<{flat}::View<'s, {ty}>, {flat}::Error>"
            ),
            None => String::new(),
        };
        format!(
            "fn set_{}(self{f}) -> ::core::result::Result<{flat}::View<'a, {name}>, {flat}::Error>",
            case.name.to_snake_case()
        )
    };
    lines!(src, "/// Create one of the cases in place");
    lines!(src, "pub trait {name}Creator<'a>: Sized {{");
    for (case, _, ty) in cases.iter() {
        lines!(src, "{};", signature(case, ty));
    }
    lines!(
        src,
        "}}\nimpl<'a> {name}Creator<'a> for {flat}::Creator<'a, {name}> {{"
    );
    for (i, (case, _, ty)) in cases.iter().enumerate() {
        let f = if case.ty.is_some() {
            "f"
        } else {
            "|w| w.unit()"
        };
        lines!(
            src,
            "{} {{ self.case::<{tag}, {ty}>({i}, {payload}, {f}) }}",
            signature(case, ty)
        );
    }
    lines!(src, "}}");
}

fn record(shm: &SharedMemory, src: &mut Source, id: TypeId, record: &Record, flat: &str) {
    let name = type_name(shm, id);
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

    let all = |f: &dyn Fn(&(String, String)) -> String| {
        fields.iter().map(f).collect::<Vec<_>>().join(" && ")
    };
    uwriteln!(
        src,
        "impl {flat}::Flat for {name} {{
            const ALWAYS_VALID: bool = {};
            fn check(view: {flat}::View<'_, Self>, checker: &mut {flat}::Checker) -> bool {{
                {}
            }}
            {}
        }}",
        all(&|(_, ty)| format!("<{ty} as {flat}::Flat>::ALWAYS_VALID")),
        all(&|(field, ty)| format!(
            "checker.nested(view.field::<{ty}>(::core::mem::offset_of!({name}, {field})))"
        )),
        schema(shm, id, flat),
    );
    assert_layout(shm, src, id, &name);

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

/// Expression which converts `value` between the type for the user (`wrap`) and the one with plain
/// leases
fn convert_leased(shm: &str, ty: &LeasedType, value: &str, wrap: bool) -> String {
    let closure = |ty: &LeasedType| format!("|v| {}", convert_leased(shm, ty, "v", wrap));
    match ty {
        LeasedType::Stream(_) if wrap => format!("{shm}::Stream::new({value})"),
        LeasedType::Future(_) if wrap => format!("{shm}::Future::new({value})"),
        LeasedType::Borrowed(_) if wrap => format!("{shm}::Borrowed::new({value})"),
        LeasedType::Stream(_) | LeasedType::Future(_) => format!("{value}.into_inner()"),
        LeasedType::Borrowed(_) => format!("{value}.into_lease()"),
        LeasedType::Option(ty) => format!("{value}.map({})", closure(ty)),
        LeasedType::Result(ok, err) => {
            let mut result = value.to_string();
            for (method, ty) in [("map", ok), ("map_err", err)] {
                if let Some(ty) = ty {
                    let _ = write!(result, ".{method}({})", closure(ty));
                }
            }
            result
        }
        LeasedType::Tuple(types) => {
            let elements: String = (types.iter().enumerate())
                .map(|(i, ty)| convert_leased(shm, ty, &format!("t.{i}"), wrap) + ", ")
                .collect();
            format!("{{ let t = {value}; ({elements}) }}")
        }
        LeasedType::Other(_) => value.to_string(),
    }
}

fn method_name(func: &Function) -> String {
    match func.kind {
        FunctionKind::Constructor(_) => "new".to_string(),
        _ => to_rust_ident(func.item_name()),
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
        import: bool,
        func: &Function,
    ) -> Option<TypedFunction> {
        let state = self.shared_memory.as_ref()?;
        state.function(resolve, interface, import, func)
    }

    pub(crate) fn finish_shared_memory(&mut self) {
        if let Some(state) = &self.shared_memory {
            let flat = format!("{}::flat", self.shared_memory_path());
            let src = named_types(state, &flat);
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

    /// Type with a `Stream`, `Future` or borrowed value inside. The latter depends on `self` for
    /// the caller (`import`).
    fn leased_type(&mut self, ty: &LeasedType, import: bool) -> String {
        let shm = self.r#gen.shared_memory_path().to_string();
        let mut case = |ty: &Option<Box<LeasedType>>| match ty {
            Some(ty) => self.leased_type(ty, import),
            None => "()".to_string(),
        };
        match ty {
            LeasedType::Stream(ty) => format!("{shm}::Stream<{}>", self.flat_type(ty)),
            LeasedType::Future(ty) => format!("{shm}::Future<{}>", self.flat_type(ty)),
            LeasedType::Borrowed(ty) if import => {
                format!("{shm}::Borrowed<'_, {}>", self.flat_type(ty))
            }
            LeasedType::Borrowed(ty) => format!("{shm}::Block<{}>", self.flat_type(ty)),
            LeasedType::Option(ty) => {
                format!("::core::option::Option<{}>", self.leased_type(ty, import))
            }
            LeasedType::Result(ok, err) => {
                format!("::core::result::Result<{}, {}>", case(ok), case(err))
            }
            LeasedType::Tuple(types) => {
                let types: String = (types.iter())
                    .map(|ty| self.leased_type(ty, import) + ", ")
                    .collect();
                format!("({types})")
            }
            LeasedType::Other(ty) => self.capture(|me| me.print_param_type(ty, true)),
        }
    }

    /// Print into a separate string
    fn capture(&mut self, f: impl FnOnce(&mut Self)) -> String {
        let prev = std::mem::take(&mut self.src);
        f(self);
        std::mem::replace(&mut self.src, prev).to_string()
    }

    /// The result if it doesn't use shared memory, `this` is the type of a constructed resource
    fn print_plain_result(&mut self, func: &Function, this: &str) {
        let FunctionKind::Constructor(id) = &func.kind else {
            return self.print_result_type(&func.result);
        };
        match classify_constructor_return_type(self.resolve, *id, &func.result) {
            ConstructorReturnType::Self_ => self.src.push_str(this),
            ConstructorReturnType::Result { err } => {
                uwrite!(self.src, "::core::result::Result<{this}, ");
                self.print_result_type(&err);
                self.src.push_str(">");
            }
        }
    }

    /// The function visible to the user, it calls the one named `wire_name`
    pub(crate) fn print_shared_memory_import(
        &mut self,
        func: &Function,
        typed: &TypedFunction,
        sig: &FnSig,
    ) {
        let shm = self.r#gen.shared_memory_path().to_string();
        let name = method_name(func);
        let wire = wire_name(func);
        let async_ = if sig.async_ { "async " } else { "" };
        let await_ = if sig.async_ { ".await" } else { "" };

        self.rustdoc(&func.docs);
        uwrite!(self.src, "pub {async_}fn {name}(");
        let mut args = Vec::new();
        let mut pool = String::new();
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
                    args.push(format!("{ident}.as_lease()"));
                }
                Some(None) => {
                    if let Some(ty) = &typed.leased_params[i] {
                        args.push(convert_leased(&shm, ty, &ident, false));
                        let ty = self.leased_type(ty, true);
                        uwrite!(self.src, "{ident}: {ty},");
                        continue;
                    }
                    let ty = self.capture(|me| me.print_param_type(&param.ty, sig.async_));
                    uwrite!(self.src, "{ident}: {ty},");
                    args.push(ident);
                }
                // the additional parameter for the result
                None => {
                    uwrite!(self.src, "{ident}: &{shm}::Pool,");
                    args.push(match typed.repeatable {
                        true => "call__.buffer()".to_string(),
                        false => format!("{ident}.take().into_memory_block()"),
                    });
                    pool = ident;
                }
            }
        }
        self.src.push_str(") -> ");
        let path = match func.kind {
            _ if sig.self_is_first_param => "self.",
            FunctionKind::Static(_)
            | FunctionKind::AsyncStatic(_)
            | FunctionKind::Constructor(_) => "Self::",
            _ => "",
        };
        let call = format!("{path}{wire}({}){await_}", args.join(", "));
        if let Some(ty) = &typed.leased_result {
            let result = convert_leased(&shm, ty, "returned__", true);
            let ty = self.leased_type(ty, true);
            uwriteln!(self.src, "{ty} {{ let returned__ = {call}; {result} }}");
            return;
        }
        match &typed.result {
            Some(ty) => {
                let ty = self.flat_type(ty);
                // `Result` even if this can't overflow: the functions look the same then
                uwriteln!(
                    self.src,
                    "::core::result::Result<{shm}::Owned<{ty}>, {shm}::CallError> {{"
                );
                match typed.repeatable {
                    // the arguments are references or plain values, so they are still there
                    true => uwriteln!(
                        self.src,
                        "let mut call__ = {pool}.call();
                        loop {{
                            let returned__ = {call};
                            if let Some(result__) = call__.finish(returned__) {{
                                return result__;
                            }}
                        }}
                        }}"
                    ),
                    false => uwriteln!(
                        self.src,
                        "let returned__ = {call};
                        Ok({pool}.receive(returned__))
                        }}"
                    ),
                }
            }
            None => {
                self.print_plain_result(func, "Self");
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
        let name = method_name(func);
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
                Some(None) => match &typed.leased_params[i] {
                    Some(ty) => self.leased_type(ty, false),
                    None => self.capture(|me| me.print_param_type(&param.ty, true)),
                },
                None => {
                    let ty = self.flat_type(typed.result.as_ref().unwrap());
                    format!("{shm}::Output<{ty}>")
                }
            };
            uwrite!(self.src, "{ident}: {ty},");
        }
        self.src.push_str(") -> ");
        if let Some(ty) = &typed.leased_result {
            let ty = self.leased_type(ty, false);
            self.src.push_str(&ty);
            return;
        }
        match &typed.result {
            Some(ty) => {
                let ty = self.flat_type(ty);
                // `Reply` includes the request for a larger buffer
                let result = if typed.repeatable { "Reply" } else { "Owned" };
                uwrite!(
                    self.src,
                    "::core::result::Result<{shm}::{result}<{ty}>, {shm}::CallError>"
                );
            }
            None => {
                self.print_plain_result(func, "Self");
                if let FunctionKind::Constructor(_) = func.kind {
                    self.src.push_str(" where Self: Sized");
                }
            }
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
                Some(None) => args.push(match &typed.leased_params[i] {
                    Some(ty) => convert_leased(&shm, ty, &ident, true),
                    None => ident,
                }),
                None => args.push(format!("{shm}::Output::new({ident})")),
            }
        }
        self.src.push_str(") -> ");
        self.print_plain_result(func, "T_");
        let call = format!("T_::{}({}){await_}", method_name(func), args.join(", "));
        if let Some(ty) = &typed.leased_result {
            let result = convert_leased(&shm, ty, "result__", false);
            uwriteln!(self.src, "{{ let result__ = {call}; {result} }}");
        } else if typed.result.is_some() {
            // errors of the interface are part of the result, so this is a bug (or a lack of
            // resources) as in the copying case
            let convert = match typed.repeatable {
                true => "into_returned",
                false => "into_memory_block",
            };
            uwriteln!(
                self.src,
                "{{
                    match {call} {{
                        Ok(reply) => reply.{convert}(),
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
