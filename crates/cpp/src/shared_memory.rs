//! The C++ specific part of the `--shared-memory` option, see
//! [`wit_bindgen_core::shared_memory`] for the changes of the signatures and the layout.
//!
//! The header `wit_shm.h` contains the types and the runtime. The generated code adds aliases for
//! them to the namespace of the host interface, a struct for each record, and uses these types in
//! the signatures of the selected functions.

use crate::{Cpp, CppInterfaceGenerator, namespace};
use heck::*;
use std::fmt::Write;
use wit_bindgen_c::to_c_ident;
use wit_bindgen_core::{
    abi::AbiVariant,
    shared_memory::{EXCHANGE, SharedMemory, TypedFunction},
    uwriteln,
    wit_parser::*,
};

impl Cpp {
    pub(crate) fn typed_function(
        &self,
        resolve: &Resolve,
        interface: Option<&WorldKey>,
        func: &Function,
    ) -> Option<TypedFunction> {
        let state = self.shared_memory.as_ref()?;
        state.function(resolve, interface, func).cloned()
    }

    /// The namespace of the host interface, which contains the aliases as well
    fn exchange_namespace(&self, resolve: &Resolve) -> String {
        let (id, _) = (resolve.interfaces.iter())
            .find(|(id, _)| resolve.id_of(*id).as_deref() == Some(EXCHANGE))
            .expect("checked by shared_memory::apply");
        let namespace = namespace(resolve, &TypeOwner::Interface(id), false, self);
        format!("::{}", namespace.join("::"))
    }

    /// Absolute name of the C++ type describing the flat layout
    fn flat_type(&self, state: &SharedMemory, ty: &Type) -> String {
        let optional = |ty: &Option<Type>| match ty {
            Some(ty) => self.flat_type(state, ty),
            None => "void".to_string(),
        };
        match ty {
            Type::Bool => "bool".into(),
            Type::U8 => "uint8_t".into(),
            Type::U16 => "uint16_t".into(),
            Type::U32 => "uint32_t".into(),
            Type::U64 => "uint64_t".into(),
            Type::S8 => "int8_t".into(),
            Type::S16 => "int16_t".into(),
            Type::S32 => "int32_t".into(),
            Type::S64 => "int64_t".into(),
            Type::F32 => "float".into(),
            Type::F64 => "double".into(),
            Type::Char => "char32_t".into(),
            Type::String => "wit::flat::String".into(),
            Type::ErrorContext => unreachable!("rejected by check_supported"),
            Type::Id(id) => match &state.resolve.types[*id].kind {
                TypeDefKind::Type(ty) => self.flat_type(state, ty),
                TypeDefKind::List(ty) => format!("wit::flat::List<{}>", self.flat_type(state, ty)),
                TypeDefKind::Option(ty) => {
                    format!("wit::flat::Option<{}>", self.flat_type(state, ty))
                }
                TypeDefKind::Result(r) => {
                    let (ok, err) = (optional(&r.ok), optional(&r.err));
                    format!("wit::flat::Result<{ok}, {err}>")
                }
                TypeDefKind::Record(_) => {
                    let name = state.resolve.types[*id].name.as_ref().unwrap();
                    format!(
                        "::{}::{}",
                        self.record_namespace(state, *id).join("::"),
                        name.to_upper_camel_case()
                    )
                }
                _ => unreachable!("rejected by check_supported"),
            },
        }
    }

    fn record_namespace(&self, state: &SharedMemory, id: TypeId) -> Vec<String> {
        let prefix = self.opts.internal_prefix.iter().cloned();
        prefix
            .chain(["flat_types".to_string(), state.record_module(id)])
            .collect()
    }

    /// Everything which depends on the types of the host interface (`namespace`)
    pub(crate) fn define_shared_memory(&mut self, namespace: &[String], aliases: bool) {
        let Some(state) = self.shared_memory.take() else {
            return;
        };
        self.dependencies.needs_wit_shm = true;
        if aliases {
            self.h_src.change_namespace(namespace);
            self.h_src.src.push_str(
                "/// Used by the templates of `wit_shm.h`
                struct SharedMemoryTypes {
                using Address = exchange::Address;
                using AttachOptions = exchange::AttachOptions;
                using Error = exchange::Error;
                using MemoryArea = exchange::MemoryArea;
                using MemoryBlock = exchange::MemoryBlock;
                using ResourceBase = wit::ResourceImportBase;
                using Returned = exchange::Returned;
                };
                using Buffer = wit::shm::Buffer<SharedMemoryTypes>;
                using CallError = wit::shm::CallError;
                template <class T> using Expected = wit::shm::Expected<T>;
                ",
            );
            for name in ["Access", "Block", "Input", "Output", "Reply"] {
                uwriteln!(
                    self.h_src.src,
                    "template <class T> using {name} = wit::shm::{name}<T, SharedMemoryTypes>;"
                );
            }
        }
        for id in state.records.iter() {
            self.flat_record(&state, *id);
        }
        self.h_src.change_namespace(&[]);
        self.shared_memory = Some(state);
    }

    fn flat_record(&mut self, state: &SharedMemory, id: TypeId) {
        let TypeDef {
            name: Some(name),
            kind: TypeDefKind::Record(record),
            docs,
            ..
        } = &state.resolve.types[id]
        else {
            unreachable!()
        };
        let namespace = self.record_namespace(state, id);
        self.h_src.change_namespace(&namespace);
        let name = name.to_upper_camel_case();
        let fields: Vec<(String, String)> = (record.fields.iter())
            .map(|f| (to_c_ident(&f.name), self.flat_type(state, &f.ty)))
            .collect();

        CppInterfaceGenerator::docs(&mut self.h_src.src, docs);
        uwriteln!(self.h_src.src, "struct {name} {{");
        for ((field, ty), Field { docs, .. }) in fields.iter().zip(record.fields.iter()) {
            CppInterfaceGenerator::docs(&mut self.h_src.src, docs);
            uwriteln!(self.h_src.src, "{ty} {field};");
        }
        let all = |f: &dyn Fn(&(String, String)) -> String| {
            fields.iter().map(f).collect::<Vec<_>>().join(" && ")
        };
        uwriteln!(
            self.h_src.src,
            "static constexpr bool kAlwaysValid = {};
            static bool Check(wit::flat::Checker &checker, const uint8_t *start) {{
            return {};
            }}
            }};",
            all(&|(_, ty)| format!("wit::flat::always_valid<{ty}>")),
            all(&|(field, ty)| format!("checker.Check<{ty}>(start + offsetof({name}, {field}))")),
        );
        let (size, align) = state.size_align(&Type::Id(id));
        uwriteln!(
            self.h_src.src,
            "static_assert(sizeof({name}) == {size} && alignof({name}) == {align}, \"layout of the canonical ABI\");"
        );
    }
}

impl CppInterfaceGenerator<'_> {
    pub(crate) fn typed_function(&self, func: &Function) -> Option<TypedFunction> {
        self.r#gen.typed_function(self.resolve, self._name, func)
    }

    fn shared_memory_type(&self, name: &str, ty: &Type) -> String {
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        format!(
            "{}::{name}<{}>",
            self.r#gen.exchange_namespace(self.resolve),
            self.r#gen.flat_type(state, ty)
        )
    }

    /// C++ type of a parameter which is passed in shared memory, or the buffer for the result
    pub(crate) fn shared_memory_param(
        &mut self,
        func: &Function,
        index: usize,
        variant: AbiVariant,
    ) -> Option<String> {
        let typed = self.typed_function(func)?;
        self.r#gen.dependencies.needs_wit_shm = true;
        let import = is_import(variant);
        match typed.params.get(index) {
            Some(Some(ty)) if import => {
                Some(format!("const {} &", self.shared_memory_type("Block", ty)))
            }
            Some(Some(ty)) => Some(self.shared_memory_type("Input", ty)),
            Some(None) => None,
            None if import => {
                let exchange = self.r#gen.exchange_namespace(self.resolve);
                Some(format!("{exchange}::Buffer &"))
            }
            None => Some(self.shared_memory_type("Output", typed.result.as_ref().unwrap())),
        }
    }

    pub(crate) fn shared_memory_result(
        &mut self,
        func: &Function,
        variant: AbiVariant,
    ) -> Option<String> {
        let ty = self.typed_function(func)?.result?;
        let name = if is_import(variant) { "Block" } else { "Reply" };
        self.r#gen.dependencies.needs_expected = true;
        let ty = self.shared_memory_type(name, &ty);
        Some(format!("std::expected<{ty}, wit::shm::CallError>"))
    }

    /// Exported function: wrap the borrowed handles
    pub(crate) fn shared_memory_arguments(
        &mut self,
        func: &Function,
        variant: AbiVariant,
        operands: &mut [String],
    ) {
        for (i, op) in operands.iter_mut().enumerate() {
            if let Some(ty) = self.shared_memory_param(func, i, variant) {
                *op = format!("{ty}({op})");
            }
        }
    }

    /// Exported function: the result as expected by the host
    pub(crate) fn shared_memory_reply(&self, func: &Function, call: String) -> String {
        match self.typed_function(func) {
            Some(TypedFunction {
                result: Some(_), ..
            }) => format!("wit::shm::detail::into_returned({call})"),
            _ => call,
        }
    }

    /// Imported function: converts the result of the host to the one expected by the user
    pub(crate) fn shared_memory_receive(&self, func: &Function) -> Option<String> {
        let ty = self.typed_function(func)?.result?;
        let buffer = to_c_ident(&func.params.last().unwrap().name);
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        let ty = self.r#gen.flat_type(state, &ty);
        Some(format!("{buffer}.Receive<{ty}>"))
    }
}

fn is_import(variant: AbiVariant) -> bool {
    matches!(
        variant,
        AbiVariant::GuestImport | AbiVariant::GuestImportAsync
    )
}
