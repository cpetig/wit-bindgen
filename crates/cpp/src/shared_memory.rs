//! The C++ specific part of the `--shared-memory` option, see
//! [`wit_bindgen_core::shared_memory`] for the changes of the signatures and the layout.
//!
//! The header `wit_shm.h` contains the types and the runtime. The generated code adds aliases for
//! them to the namespace of the host interface, a struct for each record, and uses these types in
//! the signatures of the selected functions.

use crate::{Cpp, CppInterfaceGenerator, Flavor, namespace};
use heck::*;
use std::fmt::Write;
use wit_bindgen_c::to_c_ident;
use wit_bindgen_core::{
    abi::AbiVariant,
    shared_memory::{EXCHANGE, LeasedType, SharedMemory, TypedFunction},
    uwriteln,
    wit_parser::*,
};

/// Formats before writing: `Source` removes spaces at the start of each piece with several lines
macro_rules! lines {
    ($src:expr, $($arg:tt)*) => {{
        $src.push_str(&format!($($arg)*));
        $src.push_str("\n");
    }};
}

/// The made up name of the static function `New` of an exported resource
pub(crate) const ALLOC: &str = "$alloc";

impl Cpp {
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
                TypeDefKind::FixedLengthList(ty, count) => {
                    format!("wit::flat::Array<{}, {count}>", self.flat_type(state, ty))
                }
                TypeDefKind::Option(ty) => {
                    format!("wit::flat::Option<{}>", self.flat_type(state, ty))
                }
                TypeDefKind::Result(r) => {
                    let (ok, err) = (optional(&r.ok), optional(&r.err));
                    format!("wit::flat::Result<{ok}, {err}>")
                }
                TypeDefKind::Tuple(t) => {
                    let types: Vec<_> =
                        t.types.iter().map(|ty| self.flat_type(state, ty)).collect();
                    format!("wit::flat::Tuple<{}>", types.join(", "))
                }
                TypeDefKind::Record(_)
                | TypeDefKind::Variant(_)
                | TypeDefKind::Enum(_)
                | TypeDefKind::Flags(_) => {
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
            .chain(["flat_types".to_string(), state.module(id)])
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
                using Lease = exchange::Lease;
                using MemoryArea = exchange::MemoryArea;
                using MemoryBlock = exchange::MemoryBlock;
                using Overflow = exchange::Overflow;
                using ResourceBase = wit::ResourceImportBase;
                using Returned = std::expected<MemoryBlock, Overflow>;
                };
                #ifdef __wasm__
                // The handle of an address is the address itself. This is correct for wasm32 and the
                // symmetric ABI, but handles are still 32 bits wide with a 64 bit memory.
                static_assert(sizeof(std::declval<exchange::Address &>().into_handle()) >= sizeof(void *),
                \"shared memory doesn't support wasm64: a handle can't contain an address\");
                #endif
                using Buffer = wit::shm::Buffer<SharedMemoryTypes>;
                using Pool = wit::shm::Pool<SharedMemoryTypes>;
                using CallError = wit::shm::CallError;
                template <class T> using Expected = wit::shm::Expected<T>;
                ",
            );
            for name in [
                "Access", "Block", "Borrowed", "Input", "Output", "Owned", "Reply",
            ] {
                uwriteln!(
                    self.h_src.src,
                    "template <class T> using {name} = wit::shm::{name}<T, SharedMemoryTypes>;"
                );
            }
            if state.has_streams() && !self.opts.std_future_api() {
                self.dependencies.needs_wit = true;
                self.dependencies.needs_optional = true;
                self.h_src.src.push_str(
                    "/// A stream of blocks, perhaps shared with other subscribers of the same data
                    template <class T> struct Stream : wit::StreamReader<exchange::Lease> {
                    using Reader = wit::StreamReader<exchange::Lease>;
                    Stream() = default;
                    Stream(Reader &&reader) : Reader(std::move(reader)) {}
                    /// Wait for the next element, its contents are checked by `Read`. There is no value after
                    /// the end. The publisher can't reuse the memory before the block is destroyed.
                    wit::Task<std::optional<Block<T>>> Next() {
                    auto block = co_await this->next();
                    if (!block.has_value())
                    co_return std::nullopt;
                    co_return Block<T>(std::move(*block));
                    }
                    };
                    ",
                );
            }
        }
        if aliases && state.has_futures() && !self.opts.std_future_api() {
            self.dependencies.needs_wit = true;
            self.h_src.src.push_str(
                "/// The value is a block
                template <class T> struct Future : wit::FutureReader<exchange::Lease> {
                using Reader = wit::FutureReader<exchange::Lease>;
                Future() = default;
                Future(Reader &&reader) : Reader(std::move(reader)) {}
                /// Wait for the value, its contents are checked by `Read`
                wit::Task<Block<T>> Get() { co_return Block<T>(co_await this->read()); }
                };
                ",
            );
        }
        for id in state.named.iter() {
            self.flat_named(&state, *id);
        }
        self.h_src.change_namespace(&[]);
        self.shared_memory = Some(state);
    }

    /// Typed access to the imported pub-sub interface (`namespace`)
    pub(crate) fn define_topic(&mut self, resolve: &Resolve, namespace: &[String]) {
        let has_streams = (self.shared_memory.as_ref()).is_some_and(|state| state.has_streams());
        // without coroutines there is no `Stream` either
        if !has_streams || self.opts.std_future_api() {
            return;
        }
        let exchange = self.exchange_namespace(resolve);
        self.h_src.change_namespace(namespace);
        lines!(
            self.h_src.src,
            "/// Publish values of type `T` to any number of subscribers, without copying them.
            ///
            /// To offer it to other components define a function returning `stream<T>` in WIT, the
            /// implementation returns `Subscribe`. Destroying the topic ends all streams, after the
            /// subscribers got the remaining messages. It has to exist until its tasks are finished.
            template <class T> class Topic {{
            using Types = {exchange}::SharedMemoryTypes;
            using Block = {exchange}::Block<T>;
            using Result = {exchange}::Expected<void>;
            Publisher publisher_;

            public:
            /// A pool of buffers with this size in bytes. It has to be larger than the number of messages
            /// which all subscribers together have received and still keep, otherwise `Publish`
            /// waits for them. The rest is available for unread messages.
            Topic(uint32_t buffers, uint32_t size) : publisher_(buffers, size) {{}}

            /// Only gets what is published from now on. Up to `queue` unread messages are kept for a slow
            /// subscriber, then the oldest one is lost for each new one. So 1 means: only the latest.
            {exchange}::Stream<T> Subscribe(uint32_t queue) const {{
            return publisher_.GetStream(queue);
            }}

            /// Wait for a free buffer, write a value in place and send it to all subscribers.
            /// `f` is a `bool(wit::flat::Writer &, T &)`, the result `false` gives up.
            /// This doesn't wait for subscribers to read, see `Subscribe`.
            template <class F> wit::Task<Result> Publish(F f) const {{
            auto block = co_await publisher_.Allocate();
            auto written = wit::shm::detail::write<T, Types>(block, f);
            if (!written.has_value())
            co_return written;
            auto sent = co_await publisher_.Publish(std::move(block));
            if (!sent.has_value())
            co_return wit::shm::detail::host_error(sent.error());
            co_return Result();
            }}

            /// Send existing data, for example from a different topic, without copying it
            wit::Task<void> Forward(Block block) const {{
            co_await publisher_.Forward(std::move(block).into_lease());
            }}
            }};"
        );
    }

    fn flat_named(&mut self, state: &SharedMemory, id: TypeId) {
        let ty = &state.resolve.types[id];
        let namespace = self.record_namespace(state, id);
        self.h_src.change_namespace(&namespace);
        let name = ty.name.as_ref().unwrap().to_upper_camel_case();
        CppInterfaceGenerator::docs(&mut self.h_src.src, &ty.docs);
        match &ty.kind {
            TypeDefKind::Record(record) => self.flat_record(state, id, &name, record),
            TypeDefKind::Variant(variant) => self.flat_variant(state, id, &name, variant),
            TypeDefKind::Enum(e) => {
                let cases: Vec<_> = e.cases.iter().map(|c| (&c.name, &c.docs)).collect();
                self.flat_cases(&name, tag_type(state, id), &cases);
                lines!(
                    self.h_src.src,
                    "constexpr bool FlatValid({name} value) {{
                        return static_cast<uint32_t>(value) < {};
                    }}
                    constexpr auto FlatSchema({name}) {{ {} }}",
                    cases.len(),
                    schema(state, id)
                );
            }
            TypeDefKind::Flags(flags) => {
                let raw = tag_type(state, id);
                lines!(self.h_src.src, "enum class {name} : {raw} {{\nk_None = 0,");
                for (i, flag) in flags.flags.iter().enumerate() {
                    CppInterfaceGenerator::docs(&mut self.h_src.src, &flag.docs);
                    lines!(
                        self.h_src.src,
                        "k{} = 1u << {i},",
                        to_c_ident(&flag.name).to_pascal_case()
                    );
                }
                let all = (1u64 << flags.flags.len()) - 1;
                lines!(
                    self.h_src.src,
                    "}};
                    constexpr {name} operator|({name} a, {name} b) {{
                        return static_cast<{name}>(static_cast<uint32_t>(a) | static_cast<uint32_t>(b));
                    }}
                    constexpr {name} operator&({name} a, {name} b) {{
                        return static_cast<{name}>(static_cast<uint32_t>(a) & static_cast<uint32_t>(b));
                    }}
                    constexpr bool FlatValid({name} value) {{
                        return (static_cast<uint32_t>(value) & ~{all:#x}u) == 0;
                    }}
                    constexpr auto FlatSchema({name}) {{ {} }}",
                    schema(state, id)
                );
            }
            _ => unreachable!("not a named type"),
        }
        let (size, align) = state.size_align(&Type::Id(id));
        lines!(
            self.h_src.src,
            "static_assert(sizeof({name}) == {size} && alignof({name}) == {align}, \"layout of the canonical ABI\");"
        );
    }

    fn flat_cases(&mut self, name: &str, raw: &str, cases: &[(&String, &Docs)]) {
        lines!(self.h_src.src, "enum class {name} : {raw} {{");
        for (case, docs) in cases {
            CppInterfaceGenerator::docs(&mut self.h_src.src, docs);
            lines!(self.h_src.src, "k{},", to_c_ident(case).to_pascal_case());
        }
        lines!(self.h_src.src, "}};");
    }

    fn flat_variant(&mut self, state: &SharedMemory, id: TypeId, name: &str, variant: &Variant) {
        lines!(self.h_src.src, "struct {name} {{");
        let cases: Vec<_> = (variant.cases.iter()).map(|c| (&c.name, &c.docs)).collect();
        self.flat_cases("Case", tag_type(state, id), &cases);
        // index, enumerator, suffix of the functions, type
        let cases: Vec<(usize, String, String, Option<String>)> =
            (variant.cases.iter().enumerate())
                .map(|(i, c)| {
                    (
                        i,
                        format!("Case::k{}", to_c_ident(&c.name).to_pascal_case()),
                        c.name.to_snake_case(),
                        c.ty.as_ref().map(|ty| self.flat_type(state, ty)),
                    )
                })
                .collect();
        let src = &mut self.h_src.src;
        lines!(
            src,
            "struct Storage {{
            Case tag;"
        );
        if cases.iter().any(|c| c.3.is_some()) {
            lines!(src, "union {{");
            for (i, _, _, ty) in cases.iter() {
                if let Some(ty) = ty {
                    lines!(src, "{ty} case{i};");
                }
            }
            lines!(src, "}};");
        }
        lines!(
            src,
            "}};
            {name}() = default;
            // lists are located relative to this object
            {name}(const {name} &) = delete;
            {name} &operator=(const {name} &) = delete;

            Case which() const {{ return storage_.tag; }}
            // `get_*` returns `nullptr` for a different case, `emplace_*` selects the case and
            // returns the zero initialized value to fill in"
        );
        for (i, case, suffix, ty) in cases.iter() {
            match ty {
                Some(ty) => lines!(
                    src,
                    "const {ty} *get_{suffix}() const {{
                        return storage_.tag == {case} ? &storage_.case{i} : nullptr;
                    }}
                    {ty} &emplace_{suffix}() {{
                        std::memset(static_cast<void *>(&storage_), 0, sizeof(storage_));
                        storage_.tag = {case};
                        return storage_.case{i};
                    }}"
                ),
                None => lines!(
                    src,
                    "void emplace_{suffix}() {{
                        std::memset(static_cast<void *>(&storage_), 0, sizeof(storage_));
                        storage_.tag = {case};
                    }}"
                ),
            }
        }
        lines!(
            src,
            "static constexpr bool kAlwaysValid = false;
            static bool Check([[maybe_unused]] wit::flat::Checker &checker, const uint8_t *start) {{
            Case tag;
            std::memcpy(&tag, start, sizeof(tag));
            switch (tag) {{"
        );
        for (i, case, _, ty) in cases.iter() {
            match ty {
                Some(ty) => lines!(
                    src,
                    "case {case}: return checker.Check<{ty}>(start + offsetof(Storage, case{i}));"
                ),
                None => lines!(src, "case {case}: return true;"),
            }
        }
        lines!(
            src,
            "}}
            return false;
            }}
            static constexpr auto Schema() {{ {} }}
            private:
            Storage storage_;
            }};",
            schema(state, id)
        );
    }

    fn flat_record(&mut self, state: &SharedMemory, id: TypeId, name: &str, record: &Record) {
        let fields: Vec<(String, String)> = (record.fields.iter())
            .map(|f| (to_c_ident(&f.name), self.flat_type(state, &f.ty)))
            .collect();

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
            static constexpr auto Schema() {{ {} }}
            }};",
            all(&|(_, ty)| format!("wit::flat::always_valid<{ty}>")),
            all(&|(field, ty)| format!("checker.Check<{ty}>(start + offsetof({name}, {field}))")),
            schema(state, id),
        );
    }
}

/// Body of a function returning the description for the host
fn schema(state: &SharedMemory, id: TypeId) -> String {
    let bytes: Vec<_> = (state.schema(&Type::Id(id)).iter())
        .map(|b| format!("{b:#x}"))
        .collect();
    format!("return wit::flat::detail::bytes({});", bytes.join(", "))
}

/// C++ type of the number identifying a case, or containing the flags
fn tag_type(state: &SharedMemory, id: TypeId) -> &'static str {
    match state.tag_size(id) {
        1 => "uint8_t",
        2 => "uint16_t",
        _ => "uint32_t",
    }
}

impl CppInterfaceGenerator<'_> {
    pub(crate) fn typed_function(&self, func: &Function) -> Option<TypedFunction> {
        // functions of the world have a made up name
        let interface = self._name.filter(|_| self.interface.is_some());
        let import = self.in_guest_import;
        if let (ALLOC, FunctionKind::Static(id)) = (func.name.as_str(), &func.kind) {
            // the parameters are the ones of the constructor
            let resource = self.resolve.types[*id].name.as_ref().unwrap();
            let constructor = Function {
                name: format!("[constructor]{resource}"),
                ..func.clone()
            };
            return (self.r#gen).typed_function(self.resolve, interface, import, &constructor);
        }
        (self.r#gen).typed_function(self.resolve, interface, import, func)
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
            Some(None) => {
                let ty = typed.leased_params[index].as_ref()?;
                self.leased_type(ty, import)
            }
            None if import => {
                let exchange = self.r#gen.exchange_namespace(self.resolve);
                Some(format!("{exchange}::Pool &"))
            }
            None => Some(self.shared_memory_type("Output", typed.result.as_ref().unwrap())),
        }
    }

    /// `None`: streams and futures of leases without a type, as there is no coroutine to wait for
    /// the next one. `Stream`, `Future` and `Borrowed` can be created from the plain ones, so there
    /// are implicit conversions, also for the types containing them.
    fn leased_type(&mut self, ty: &LeasedType, import: bool) -> Option<String> {
        self.r#gen.dependencies.needs_wit_shm = true;
        (!self.r#gen.opts.std_future_api() || !ty.is_async())
            .then(|| self.leased_type_name(ty, import))
    }

    fn leased_type_name(&mut self, ty: &LeasedType, import: bool) -> String {
        match ty {
            LeasedType::Stream(ty) => self.shared_memory_type("Stream", ty),
            LeasedType::Future(ty) => self.shared_memory_type("Future", ty),
            LeasedType::Borrowed(ty) if import => self.shared_memory_type("Borrowed", ty),
            LeasedType::Borrowed(ty) => self.shared_memory_type("Block", ty),
            LeasedType::Option(ty) => {
                self.r#gen.dependencies.needs_optional = true;
                format!("std::optional<{}>", self.leased_type_name(ty, import))
            }
            LeasedType::Result(ok, err) => {
                self.r#gen.dependencies.needs_expected = true;
                let ok = match ok {
                    Some(ty) => self.leased_type_name(ty, import),
                    None => "void".to_string(),
                };
                let err = match err {
                    Some(ty) => self.leased_type_name(ty, import),
                    None => {
                        self.r#gen.dependencies.needs_wit = true;
                        "wit::Void".to_string()
                    }
                };
                format!("std::expected<{ok}, {err}>")
            }
            LeasedType::Tuple(types) => {
                self.r#gen.dependencies.needs_tuple = true;
                let types: Vec<_> = (types.iter())
                    .map(|ty| self.leased_type_name(ty, import))
                    .collect();
                format!("std::tuple<{}>", types.join(", "))
            }
            LeasedType::Other(ty) => self.type_name(ty, &[], Flavor::InStruct),
        }
    }

    pub(crate) fn shared_memory_result(
        &mut self,
        func: &Function,
        variant: AbiVariant,
    ) -> Option<String> {
        let typed = self.typed_function(func)?;
        if let Some(ty) = &typed.leased_result {
            return self.leased_type(ty, is_import(variant));
        }
        let ty = typed.result?;
        // `Reply` includes the request for a larger buffer
        let name = match typed.repeatable && !is_import(variant) {
            true => "Reply",
            false => "Owned",
        };
        self.r#gen.dependencies.needs_expected = true;
        let ty = self.shared_memory_type(name, &ty);
        Some(format!("std::expected<{ty}, wit::shm::CallError>"))
    }

    /// Exported function: wrap the handles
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
            Some(typed) if typed.result.is_some() => {
                let convert = match typed.repeatable {
                    true => "into_returned",
                    false => "into_memory_block",
                };
                format!("wit::shm::detail::{convert}({call})")
            }
            _ => call,
        }
    }

    /// Imported function: how to get the result
    pub(crate) fn shared_memory_receive(
        &self,
        func: &Function,
        variant: AbiVariant,
    ) -> Option<Receive> {
        let typed = self.typed_function(func)?;
        let ty = typed.result?;
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        // a callback can't start the next call
        let callback = variant == AbiVariant::GuestImportAsync && self.r#gen.opts.std_future_api();
        Some(Receive {
            pool: to_c_ident(&func.params.last().unwrap().name),
            ty: self.r#gen.flat_type(state, &ty),
            repeatable: typed.repeatable,
            callback,
        })
    }
}

/// An imported function with a result in shared memory
pub(crate) struct Receive {
    /// Name of the parameter
    pool: String,
    /// The contents of the block
    ty: String,
    /// Can the callee ask for a larger buffer?
    repeatable: bool,
    /// No loop is possible, so the user gets an error instead
    callback: bool,
}

/// Used instead of the last argument, this hands over a buffer
pub(crate) const CALL_BUFFER: &str = "_call.Buffer()";

impl Receive {
    /// The function around `code`
    pub(crate) fn wrap(&self, code: &str) -> String {
        let call = format!("auto _call = {}.Begin();", self.pool);
        match self.repeatable && !self.callback {
            true => format!("{call}\nfor (;;) {{\n{code}}}\n"),
            false => format!("{call}\n{code}"),
        }
    }

    /// Statements and expression which convert the result of the host to the one expected by the user
    pub(crate) fn convert(&self, returned: &str) -> (String, String) {
        let ty = &self.ty;
        if self.repeatable && !self.callback {
            let finish = format!(
                "auto _result = _call.Finish<{ty}>(std::move({returned}));
                if (!_result.has_value()) continue;\n"
            );
            (finish, "std::move(_result.value())".to_string())
        } else {
            let receive = if self.repeatable { "Check" } else { "Receive" };
            let result = format!("_call.{receive}<{ty}>(std::move(_returned))");
            (format!("auto &&_returned = {returned};\n"), result)
        }
    }
}

fn is_import(variant: AbiVariant) -> bool {
    matches!(
        variant,
        AbiVariant::GuestImport | AbiVariant::GuestImportAsync
    )
}
