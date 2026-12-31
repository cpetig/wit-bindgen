//! The C specific part of the `--shared-memory` option, see [`wit_bindgen_core::shared_memory`]
//! for the changes of the signatures and the layout.
//!
//! `shared_memory.h` and `shared_memory.c` are templates for the part of the runtime which doesn't
//! depend on the types. This module adds a struct for each type and typed functions for each
//! parameter and result. Calling a function of the runtime with a pointer to a different
//! function type would be undefined (and traps in wasm), so `T_fill` passes the typed one along.

use crate::{C, Enabled, InterfaceGenerator, interface_identifier, to_c_ident};
use heck::*;
use indexmap::IndexSet;
use std::fmt::Write as _;
use wit_bindgen_core::{
    shared_memory::{AsyncType, EXCHANGE, PUB_SUB, SharedMemory, TypedFunction},
    uwriteln,
    wit_parser::*,
};

const HEADER: &str = include_str!("shared_memory.h");
const SOURCE: &str = include_str!("shared_memory.c");

/// Replaces `$w` (world), `$x` (host interface), their upper case variants, and `$HANDLE`
struct Names {
    world: String,
    exchange: String,
    /// C type of a handle
    handle: &'static str,
}

impl Names {
    fn expand(&self, template: &str) -> String {
        template
            .replace("$w", &self.world)
            .replace("$W", &self.world.to_shouty_snake_case())
            .replace("$x", &self.exchange)
            .replace("$X", &self.exchange.to_shouty_snake_case())
            .replace("$HANDLE", self.handle)
    }
}

/// Typed access to the pub-sub interface (`$p`)
const TOPIC_TYPE: &str = "
// Publishes values to any number of subscribers, without copying them. To offer it to other
// components define a function returning a stream in WIT, which returns `$T_topic_subscribe`.
// To publish a value: `$T_topic_allocate`, `$T_create`, fill in the value,
// `$T_publish`, drop the buffer, and then `$T_topic_send`.
typedef struct $T_topic_t {
  $p_own_publisher_t publisher;
} $T_topic_t;

";
/// documentation, signature and body
const TOPIC: &[(&str, &str, &str)] = &[
    (
        "// A pool of buffers with this size in bytes. It has to be larger than the number of messages which
// all subscribers together have received and still keep, otherwise `$T_topic_allocate`
// waits for them. The rest is available for unread messages.
",
        "$T_topic_t $T_topic_new(uint32_t buffers, uint32_t size)",
        "return ($T_topic_t) { $p_constructor_publisher(buffers, size) };",
    ),
    (
        "// Ends all streams, after the subscribers got the remaining messages. Not before the calls of
// `$T_topic_allocate` and `$T_topic_send` returned.
",
        "void $T_topic_drop($T_topic_t topic)",
        "$p_publisher_drop_own(topic.publisher);",
    ),
    (
        "// Only gets what is published from now on. Up to `queue` unread messages are kept for a slow
// subscriber, then the oldest one is lost for each new one. So 1 means: only the latest.
// Each element is a block containing a `$T_t`.
",
        "$p_stream_own_memory_block_t $T_topic_subscribe($T_topic_t topic, uint32_t queue)",
        "return $p_method_publisher_get_stream($p_borrow_publisher(topic.publisher), queue);",
    ),
    (
        "// Wait for a free buffer. `buffer` has to stay valid until the subtask returned.
",
        "$w_subtask_status_t $T_topic_allocate($T_topic_t topic, $x_own_memory_block_t *buffer)",
        "return $p_method_publisher_allocate($p_borrow_publisher(topic.publisher), buffer);",
    ),
    (
        "// Send a block to all subscribers, this can also be an existing one, for example from a different
// topic. The block is dropped. This doesn't wait for subscribers to read, but the call can be delayed like any
// other: `result` has to stay valid until the subtask returned, check it with `$T_topic_sent`.
",
        "$w_subtask_status_t $T_topic_send($T_topic_t topic, $T_block_t block, $p_result_void_error_t *result)",
        "return $p_method_publisher_publish($p_borrow_publisher(topic.publisher), ($x_own_memory_block_t) { block.__handle }, result);",
    ),
    (
        "",
        "$w_shm_status_t $T_topic_sent(const $p_result_void_error_t *result)",
        "return result->is_err ? $W_SHM_HOST_ERROR(result->val.err) : $W_SHM_OK;",
    ),
];

/// Generates the types and functions in the order of their dependencies
struct Types<'a> {
    state: &'a SharedMemory,
    names: Names,
    autodrop: bool,
    /// see [`C::needs_drop_borrow`]
    drop_borrow: bool,
    defined: IndexSet<String>,
    header: String,
    source: String,
}

impl Types<'_> {
    /// Name of a type without the prefix and the `_t` suffix. The number of components of each
    /// constructor is fixed, so this is unique.
    fn name(&self, ty: &Type) -> String {
        name(self.state, ty)
    }

    fn c_type(&self, ty: &Type) -> String {
        c_type(self.state, &self.names.world, ty)
    }

    /// The function which checks a value, `NULL` if this isn't necessary
    fn check(&self, ty: &Type) -> String {
        if self.state.always_valid(ty) {
            "NULL".to_string()
        } else {
            format!("{}_flat_{}_check", self.names.world, self.name(ty))
        }
    }

    fn define(&mut self, ty: &Type) {
        let state = self.state;
        let Type::Id(id) = ty else { return };
        let prefix = format!("{}_flat_{}", self.names.world, self.name(ty));
        match &state.resolve.types[*id].kind {
            TypeDefKind::Type(ty) => self.define(ty),
            TypeDefKind::List(element) => {
                self.define(element);
                if self.defined.insert(prefix.clone()) {
                    self.define_list(&prefix, element);
                }
            }
            TypeDefKind::FixedLengthList(element, count) => {
                self.define(element);
                if self.defined.insert(prefix.clone()) {
                    let c_type = self.c_type(element);
                    let _ = write!(
                        self.header,
                        "
typedef struct {prefix}_t {{
  {c_type} items[{count}];
}} {prefix}_t;
"
                    );
                    let condition = format!(
                        "{}_shm_check_array(checker, p, {count}, sizeof({c_type}), {})",
                        self.names.world,
                        self.check(element)
                    );
                    self.define_check(ty, &prefix, &condition);
                }
            }
            TypeDefKind::Option(payload) => {
                self.define(payload);
                if self.defined.insert(prefix.clone()) {
                    let c_type = self.c_type(payload);
                    let _ = write!(
                        self.header,
                        "
typedef struct {prefix}_t {{
  bool is_some;
  {c_type} val;
}} {prefix}_t;
"
                    );
                    let some = self.check_field(&prefix, "val", payload);
                    self.define_check(ty, &prefix, &format!("*p == 0 || (*p == 1 && {some})"));
                }
            }
            TypeDefKind::Result(r) => {
                r.ok.iter().chain(&r.err).for_each(|ty| self.define(ty));
                if self.defined.insert(prefix.clone()) {
                    self.define_result(ty, &prefix, r);
                }
            }
            TypeDefKind::Record(record) => {
                record.fields.iter().for_each(|f| self.define(&f.ty));
                if self.defined.insert(prefix.clone()) {
                    let _ = writeln!(self.header, "\ntypedef struct {prefix}_t {{");
                    for f in record.fields.iter() {
                        let (c_type, field) = (self.c_type(&f.ty), to_c_ident(&f.name));
                        for line in f.docs.contents.iter().flat_map(|d| d.trim().lines()) {
                            let _ = writeln!(self.header, "  // {line}");
                        }
                        let _ = writeln!(self.header, "  {c_type} {field};");
                    }
                    let _ = writeln!(self.header, "}} {prefix}_t;");
                    let fields: Vec<_> = (record.fields.iter())
                        .map(|f| (to_c_ident(&f.name), f.ty))
                        .collect();
                    self.define_check_fields(ty, &prefix, &fields);
                }
            }
            TypeDefKind::Tuple(tuple) => {
                tuple.types.iter().for_each(|ty| self.define(ty));
                if self.defined.insert(prefix.clone()) {
                    let fields: Vec<_> = (tuple.types.iter().enumerate())
                        .map(|(i, ty)| (format!("f{i}"), *ty))
                        .collect();
                    let _ = writeln!(self.header, "\ntypedef struct {prefix}_t {{");
                    for (field, ty) in fields.iter() {
                        let _ = writeln!(self.header, "  {} {field};", self.c_type(ty));
                    }
                    let _ = writeln!(self.header, "}} {prefix}_t;");
                    self.define_check_fields(ty, &prefix, &fields);
                }
            }
            TypeDefKind::Variant(variant) => {
                (variant.cases.iter().filter_map(|c| c.ty.as_ref())).for_each(|ty| self.define(ty));
                if self.defined.insert(prefix.clone()) {
                    self.define_variant(ty, *id, &prefix, variant);
                }
            }
            TypeDefKind::Enum(e) => {
                if self.defined.insert(prefix.clone()) {
                    let raw = tag_type(state, *id);
                    let _ = writeln!(self.header, "\ntypedef {raw} {prefix}_t;");
                    let cases: Vec<_> = e.cases.iter().map(|c| c.name.as_str()).collect();
                    self.define_cases(&prefix, &cases, |i| i.to_string());
                    let condition = format!("*(const {raw} *) p < {}", cases.len());
                    self.define_check(ty, &prefix, &condition);
                }
            }
            TypeDefKind::Flags(f) => {
                if self.defined.insert(prefix.clone()) {
                    let raw = tag_type(state, *id);
                    let _ = writeln!(self.header, "\ntypedef {raw} {prefix}_t;");
                    let cases: Vec<_> = f.flags.iter().map(|c| c.name.as_str()).collect();
                    self.define_cases(&prefix, &cases, |i| format!("(1u << {i})"));
                    let all = (1u64 << cases.len()) - 1;
                    let condition = format!("(*(const {raw} *) p & ~{all:#x}u) == 0");
                    self.define_check(ty, &prefix, &condition);
                }
            }
            _ => unreachable!("rejected by check_supported"),
        }
    }

    fn define_cases(&mut self, prefix: &str, names: &[&str], value: impl Fn(usize) -> String) {
        let prefix = prefix.to_shouty_snake_case();
        for (i, name) in names.iter().enumerate() {
            let name = name.to_shouty_snake_case();
            let _ = writeln!(self.header, "#define {prefix}_{name} {}", value(i));
        }
    }

    fn define_variant(&mut self, ty: &Type, id: TypeId, prefix: &str, variant: &Variant) {
        let raw = tag_type(self.state, id);
        let _ = writeln!(self.header, "\ntypedef struct {prefix}_t {{\n  {raw} tag;");
        if variant.cases.iter().any(|c| c.ty.is_some()) {
            let _ = writeln!(self.header, "  union {{");
            for case in variant.cases.iter() {
                if let Some(ty) = &case.ty {
                    let (c_type, name) = (self.c_type(ty), to_c_ident(&case.name));
                    let _ = writeln!(self.header, "    {c_type} {name};");
                }
            }
            let _ = writeln!(self.header, "  }} val;");
        }
        let _ = writeln!(self.header, "}} {prefix}_t;");
        let names: Vec<_> = variant.cases.iter().map(|c| c.name.as_str()).collect();
        self.define_cases(prefix, &names, |i| i.to_string());

        let mut condition = String::new();
        for (i, case) in variant.cases.iter().enumerate() {
            let check = match &case.ty {
                Some(ty) => {
                    self.check_field(prefix, &format!("val.{}", to_c_ident(&case.name)), ty)
                }
                None => "true".to_string(),
            };
            if check != "true" {
                let _ = write!(condition, "*(const {raw} *) p == {i} ? {check} :\n    ");
            }
        }
        let _ = write!(condition, "*(const {raw} *) p < {}", names.len());
        self.define_check(ty, prefix, &condition);
    }

    fn define_check_fields(&mut self, ty: &Type, prefix: &str, fields: &[(String, Type)]) {
        let checks: Vec<String> = (fields.iter())
            .filter(|(_, ty)| !self.state.always_valid(ty))
            .map(|(name, ty)| self.check_field(prefix, name, ty))
            .collect();
        self.define_check(ty, prefix, &checks.join(" &&\n    "));
    }

    fn check_field(&self, prefix: &str, field: &str, ty: &Type) -> String {
        match self.check(ty).as_str() {
            "NULL" => "true".to_string(),
            check => format!("{check}(checker, p + offsetof({prefix}_t, {field}))"),
        }
    }

    fn define_check(&mut self, ty: &Type, prefix: &str, condition: &str) {
        let (size, align) = self.state.size_align(ty);
        let _ = writeln!(
            self.source,
            "\n_Static_assert(sizeof({prefix}_t) == {size} && _Alignof({prefix}_t) == {align}, \"layout of the canonical ABI\");"
        );
        if !self.state.always_valid(ty) {
            let world = &self.names.world;
            // the parameter is unused by a result without any payload
            let _ = write!(
                self.source,
                "
static bool {prefix}_check({world}_shm_checker_t *checker, const uint8_t *p) {{
  (void) checker;
  return {condition};
}}
"
            );
        }
    }

    fn define_list(&mut self, prefix: &str, element: &Type) {
        let world = &self.names.world;
        let c_type = self.c_type(element);
        let check = self.check(element);
        let _ = write!(
            self.header,
            "
typedef struct {prefix}_t {{
  uint32_t offset;
  uint32_t len;
}} {prefix}_t;

static inline const {c_type} *{prefix}_data(const {prefix}_t *list) {{
  return (const {c_type} *) (const void *) ((const uint8_t *) list + list->offset);
}}
// Returns the elements to fill in, NULL if the buffer is too small
static inline {c_type} *{prefix}_allocate({world}_shm_writer_t *writer, {prefix}_t *list, size_t count) {{
  return ({c_type} *) {world}_shm_allocate(writer, list, count, sizeof({c_type}), __alignof__({c_type}));
}}
"
        );
        if !matches!(element, Type::Id(_) | Type::String) {
            let _ = writeln!(
                self.header,
                "bool {prefix}_copy({world}_shm_writer_t *writer, {prefix}_t *list, const {c_type} *data, size_t count);"
            );
            let _ = write!(
                self.source,
                "
bool {prefix}_copy({world}_shm_writer_t *writer, {prefix}_t *list, const {c_type} *data, size_t count) {{
  {c_type} *dest = {prefix}_allocate(writer, list, count);
  if (dest != NULL && count > 0) {{
    memcpy(dest, data, count * sizeof({c_type}));
  }}
  return dest != NULL;
}}
"
            );
        }
        let _ = write!(
            self.source,
            "
static bool {prefix}_check({world}_shm_checker_t *checker, const uint8_t *p) {{
  return {world}_shm_check_list(checker, p, sizeof({c_type}), _Alignof({c_type}), {check});
}}
"
        );
    }

    fn define_result(&mut self, ty: &Type, prefix: &str, r: &Result_) {
        let _ = writeln!(
            self.header,
            "\ntypedef struct {prefix}_t {{\n  bool is_err;"
        );
        if r.ok.is_some() || r.err.is_some() {
            let _ = writeln!(self.header, "  union {{");
            for (name, payload) in [("ok", &r.ok), ("err", &r.err)] {
                if let Some(ty) = payload {
                    let _ = writeln!(self.header, "    {} {name};", self.c_type(ty));
                }
            }
            let _ = writeln!(self.header, "  }} val;");
        }
        let _ = writeln!(self.header, "}} {prefix}_t;");
        let case = |name, payload: &Option<Type>| match payload {
            Some(ty) => self.check_field(prefix, name, ty),
            None => "true".to_string(),
        };
        let (ok, err) = (case("val.ok", &r.ok), case("val.err", &r.err));
        let condition = format!("*p == 0 ? {ok} : (*p == 1 && {err})");
        self.define_check(ty, prefix, &condition);
    }

    /// Functions for a type which is the contents of a whole block
    fn define_root(&mut self, ty: &Type) {
        self.define(ty);
        let prefix = format!("{}_flat_{}", self.names.world, self.name(ty));
        if !self.defined.insert(format!("{prefix} root")) {
            return;
        }
        let check = self.check(ty);
        let schema = self.state.schema(ty);
        let expand = |template: &str| {
            (self.names.expand(template))
                .replace("$T", &prefix)
                .replace("$CHECK", &check)
        };
        let mut functions: Vec<(&str, &str, &str)> = vec![
            (
                "// Not copying the contents: keep an argument after the call, or pass it on\n",
                "$T_block_t $T_clone($T_borrow_t block)",
                "$T_block_t result = { $x_method_memory_block_clone(($x_borrow_memory_block_t) { block.__handle }).__handle };
  return result;",
            ),
            (
                "",
                "void $T_drop($T_block_t block)",
                "$x_memory_block_drop_own(($x_own_memory_block_t) { block.__handle });",
            ),
            (
                "",
                "$T_borrow_t $T_borrow($T_block_t block)",
                "return ($T_borrow_t) { block.__handle };",
            ),
            (
                "// An element of a stream or future, the contents are checked by `$T_read`\n",
                "$T_block_t $T_from_memory_block($x_own_memory_block_t block)",
                "return ($T_block_t) { block.__handle };",
            ),
            (
                "// To write it to a stream or future\n",
                "$x_own_memory_block_t $T_into_memory_block($T_block_t block)",
                "return ($x_own_memory_block_t) { block.__handle };",
            ),
            (
                "// Attach (or copy) the contents and check them, end the access with `$w_shm_close`.
// There is nothing to close after an error.\n",
                "$w_shm_status_t $T_read($T_borrow_t block, $w_shm_reader_t *reader, const $T_t **value)",
                "const void *start;
  $w_shm_status_t status = $w_shm_read(($x_borrow_memory_block_t) { block.__handle }, reader, &start, sizeof($T_t), _Alignof($T_t), $CHECK, $T_schema, sizeof($T_schema));
  *value = (const $T_t *) start;
  return status;",
            ),
            (
                "// Start to write a value to the buffer, end this with `$T_publish`\n",
                "$w_shm_status_t $T_create($w_shm_writer_t *writer, $x_borrow_memory_block_t buffer, $T_t **value)",
                "void *start;
  $w_shm_status_t status = $w_shm_create(writer, buffer, &start, sizeof($T_t), _Alignof($T_t));
  *value = ($T_t *) start;
  return status;",
            ),
            (
                "// The buffer can be used again once the block (and all of its clones) is dropped\n",
                "$w_shm_status_t $T_publish($w_shm_writer_t *writer, $T_block_t *block)",
                "$x_own_memory_block_t lease = { 0 };
  $w_shm_status_t status = $w_shm_publish(writer, $T_schema, sizeof($T_schema), &lease);
  block->__handle = lease.__handle;
  return status;",
            ),
            (
                "// The result of an imported function which got this buffer. `required` is the sufficient size
// after $W_SHM_OVERFLOW, it can be NULL.\n",
                "$w_shm_status_t $T_receive($x_borrow_memory_block_t buffer, const $x_returned_t *returned, $T_block_t *block, uint32_t *required)",
                "$x_own_memory_block_t result = { 0 };
  $w_shm_status_t status = $w_shm_receive(buffer, returned, &result, required);
  block->__handle = result.__handle;
  return status;",
            ),
            (
                "// The result of an exported function. If the buffer of the caller is too small `fill` is called
// again with larger ones, so it should only write the value and do nothing else. It
// returns false to give up. `ret` isn't changed after an error.\n",
                "$w_shm_status_t $T_fill($x_borrow_memory_block_t buffer, bool (*fill)($w_shm_writer_t *writer, $T_t *value, void *context), void *context, $x_returned_t *ret)",
                "$T_fill_context_t typed = { fill, context };
  return $w_shm_reply(buffer, sizeof($T_t), _Alignof($T_t), $T_schema, sizeof($T_schema), $T_fill_typed, &typed, ret);",
            ),
            (
                "// Return an existing block as the result of an exported function\n",
                "void $T_forward($T_block_t block, $x_returned_t *ret)",
                "ret->tag = $X_RETURNED_OTHER;
  ret->val.other.__handle = block.__handle;",
            ),
        ];
        if self.drop_borrow {
            functions.insert(
                2,
                (
                    if self.autodrop {
                        "// Required for each argument of an exported async function\n"
                    } else {
                        "// Required for each argument of an exported function\n"
                    },
                    "void $T_drop_borrow($T_borrow_t block)",
                    "$x_memory_block_drop_borrow(($x_borrow_memory_block_t) { block.__handle });",
                ),
            );
        }
        let mut header = expand(
            "
// A block containing a `$T_t`
typedef struct $T_block_t {
  $HANDLE __handle;
} $T_block_t;

typedef struct $T_borrow_t {
  $HANDLE __handle;
} $T_borrow_t;

",
        );
        let mut source = expand(
            "
typedef struct {
  bool (*fill)($w_shm_writer_t *writer, $T_t *value, void *context);
  void *context;
} $T_fill_context_t;

static bool $T_fill_typed($w_shm_writer_t *writer, void *value, void *context) {
  $T_fill_context_t *typed = ($T_fill_context_t *) context;
  return typed->fill(writer, ($T_t *) value, typed->context);
}
",
        );
        let schema: Vec<_> = schema.iter().map(|b| format!("{b:#x}")).collect();
        source.push_str(&expand(&format!(
            "\n// describes the type for the host\nstatic const uint8_t $T_schema[] = {{ {} }};\n",
            schema.join(", ")
        )));
        for (docs, signature, body) in functions {
            header.push_str(&expand(&format!("{docs}{signature};\n")));
            source.push_str(&expand(&format!("\n{signature} {{\n  {body}\n}}\n")));
        }
        self.header.push_str(&header);
        self.source.push_str(&source);
    }
}

fn name(state: &SharedMemory, ty: &Type) -> String {
    let optional = |ty: &Option<Type>| match ty {
        Some(ty) => name(state, ty),
        None => "void".to_string(),
    };
    match ty {
        Type::Bool => "bool".into(),
        Type::U8 => "u8".into(),
        Type::U16 => "u16".into(),
        Type::U32 => "u32".into(),
        Type::U64 => "u64".into(),
        Type::S8 => "s8".into(),
        Type::S16 => "s16".into(),
        Type::S32 => "s32".into(),
        Type::S64 => "s64".into(),
        Type::F32 => "f32".into(),
        Type::F64 => "f64".into(),
        Type::Char => "char".into(),
        Type::String => "string".into(),
        Type::ErrorContext => unreachable!("rejected by check_supported"),
        Type::Id(id) => match &state.resolve.types[*id].kind {
            TypeDefKind::Type(ty) => name(state, ty),
            TypeDefKind::List(ty) => format!("list_{}", name(state, ty)),
            TypeDefKind::FixedLengthList(ty, count) => format!("array{count}_{}", name(state, ty)),
            TypeDefKind::Option(ty) => format!("option_{}", name(state, ty)),
            TypeDefKind::Result(r) => {
                format!("result_{}_{}", optional(&r.ok), optional(&r.err))
            }
            TypeDefKind::Tuple(t) => {
                let types: Vec<_> = t.types.iter().map(|ty| name(state, ty)).collect();
                format!("tuple{}_{}", types.len(), types.join("_"))
            }
            TypeDefKind::Record(_)
            | TypeDefKind::Variant(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Flags(_) => {
                let name = state.resolve.types[*id].name.as_ref().unwrap();
                format!("{}_{}", state.module(*id), name.to_snake_case())
            }
            _ => unreachable!("rejected by check_supported"),
        },
    }
}

/// C type of the number identifying a case, or containing the flags
fn tag_type(state: &SharedMemory, id: TypeId) -> &'static str {
    match state.tag_size(id) {
        1 => "uint8_t",
        2 => "uint16_t",
        _ => "uint32_t",
    }
}

fn c_type(state: &SharedMemory, world: &str, ty: &Type) -> String {
    match ty {
        Type::Bool => "bool".into(),
        Type::U8 => "uint8_t".into(),
        Type::U16 => "uint16_t".into(),
        Type::U32 | Type::Char => "uint32_t".into(),
        Type::U64 => "uint64_t".into(),
        Type::S8 => "int8_t".into(),
        Type::S16 => "int16_t".into(),
        Type::S32 => "int32_t".into(),
        Type::S64 => "int64_t".into(),
        Type::F32 => "float".into(),
        Type::F64 => "double".into(),
        Type::Id(id) => match &state.resolve.types[*id].kind {
            TypeDefKind::Type(ty) => c_type(state, world, ty),
            _ => format!("{world}_flat_{}_t", name(state, ty)),
        },
        _ => format!("{world}_flat_{}_t", name(state, ty)),
    }
}

/// The host interface can return its errors in two ways
fn host_functions(sig_flattening: bool) -> String {
    let mut result = String::new();
    for (name, function, params, args, output) in [
        (
            "attach",
            "$x_method_memory_block_attach",
            "$x_borrow_memory_block_t block, $x_attach_options_t options, $x_memory_area_t *ret",
            "block, options",
            Some("$x_result_memory_area_error_t"),
        ),
        (
            "add_storage",
            "$x_static_memory_block_add_storage",
            "$x_memory_area_t *area",
            "area",
            None,
        ),
        (
            "lease",
            "$x_method_memory_block_lease",
            "$x_borrow_memory_block_t block, $x_own_memory_block_t *ret",
            "block",
            Some("$x_result_own_memory_block_error_t"),
        ),
        (
            "detach_checked",
            "$x_method_memory_block_detach_checked",
            "$x_borrow_memory_block_t block, uint32_t size, $w_list_u8_t *schema",
            "block, size, schema",
            None,
        ),
        (
            "read",
            "$x_method_memory_block_read",
            "$x_borrow_memory_block_t block, $x_memory_area_t *area",
            "block, area",
            None,
        ),
    ] {
        let body = if sig_flattening {
            let ret = if output.is_some() { ", ret" } else { "" };
            format!(
                "$x_error_t error;
  return {function}({args}{ret}, &error) ? $W_SHM_OK : $W_SHM_HOST_ERROR(error);"
            )
        } else {
            let ty = output.unwrap_or("$x_result_void_error_t");
            let ok = if output.is_some() {
                "  *ret = result.val.ok;\n"
            } else {
                ""
            };
            format!(
                "{ty} result;
  {function}({args}, &result);
  if (result.is_err) {{
    return $W_SHM_HOST_ERROR(result.val.err);
  }}
{ok}  return $W_SHM_OK;"
            )
        };
        result.push_str(&format!(
            "
__attribute__((unused))
static $w_shm_status_t $w_shm_host_{name}({params}) {{
  {body}
}}
"
        ));
    }
    result
}

impl C {
    /// Everything which depends on the host interface, called after its definition
    pub(crate) fn define_shared_memory(&mut self, resolve: &Resolve, key: &WorldKey) {
        let Some(state) = &self.shared_memory else {
            return;
        };
        let names = Names {
            world: self.world.to_snake_case(),
            exchange: interface_identifier(key, resolve, false, &self.renamed_interfaces),
            handle: if self.opts.symmetric {
                "uint8_t *"
            } else {
                "int32_t"
            },
        };
        let mut types = Types {
            state,
            autodrop: self.opts.autodrop_borrows == Enabled::Yes,
            drop_borrow: self.needs_drop_borrow(),
            defined: Default::default(),
            header: names.expand(HEADER),
            source: names.expand(&host_functions(!self.opts.no_sig_flattening)),
            names,
        };
        types.source.push_str(&types.names.expand(SOURCE));
        for ty in state.block_types() {
            types.define_root(&ty);
        }
        let Types { header, source, .. } = types;
        self.src.h_defs(&header);
        self.src.c_helpers(&source);
        self.c_include("<string.h>");
    }
}

impl C {
    /// Functions to publish each type which is the element of a stream, called after the definition
    /// of the pub-sub interface
    pub(crate) fn define_topics(&mut self, resolve: &Resolve, key: &WorldKey) {
        let Some(state) = &self.shared_memory else {
            return;
        };
        let identifier =
            |key: &WorldKey| interface_identifier(key, resolve, false, &self.renamed_interfaces);
        let (exchange, _) = (resolve.interfaces.iter())
            .find(|(id, _)| is_exchange(resolve, *id))
            .expect("checked by shared_memory::apply");
        let names = Names {
            world: self.world.to_snake_case(),
            exchange: identifier(&WorldKey::Interface(exchange)),
            handle: "",
        };
        let pub_sub = identifier(key);
        let (mut header, mut source) = (String::new(), String::new());
        // different types can have the same name after resolving aliases
        let types: IndexSet<String> = (state.stream_types().iter())
            .map(|ty| format!("{}_flat_{}", names.world, name(state, ty)))
            .collect();
        for ty in types {
            let expand = |template: &str| {
                (names.expand(template))
                    .replace("$T", &ty)
                    .replace("$p", &pub_sub)
            };
            header.push_str(&expand(TOPIC_TYPE));
            for (docs, signature, body) in TOPIC {
                header.push_str(&expand(&format!("{docs}{signature};\n")));
                source.push_str(&expand(&format!("\n{signature} {{\n  {body}\n}}\n")));
            }
        }
        self.src.h_defs(&header);
        self.src.c_helpers(&source);
    }
}

impl InterfaceGenerator<'_> {
    pub(crate) fn typed_function(&self, func: &Function) -> Option<TypedFunction> {
        let state = self.r#gen.shared_memory.as_ref()?;
        let key = self.interface.map(|(_, key)| key);
        state.function(self.resolve, key, self.in_import, func)
    }

    /// C type of a parameter which is passed in shared memory
    pub(crate) fn shared_memory_param(&self, func: &Function, index: usize) -> Option<String> {
        let typed = self.typed_function(func)?;
        let ty = (*typed.params.get(index)?)?;
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        Some(format!(
            "{}_flat_{}_borrow_t",
            self.r#gen.world.to_snake_case(),
            name(state, &ty)
        ))
    }

    /// The type of the result isn't part of the signature
    pub(crate) fn shared_memory_docs(&mut self, func: &Function) {
        let Some(typed) = self.typed_function(func) else {
            return;
        };
        let state = self.r#gen.shared_memory.as_ref().unwrap();
        let world = self.r#gen.world.to_snake_case();
        if let Some(ty) = &typed.result {
            let ty = c_type(state, &world, ty);
            uwriteln!(
                self.src.h_fns,
                "// The result is a block containing a `{ty}`"
            );
        }
        let mut lines = Vec::new();
        for (param, ty) in func.params.iter().zip(&typed.async_params) {
            if let Some(ty) = ty {
                async_docs(state, &world, ty, &to_c_ident(&param.name), &mut lines);
            }
        }
        match &typed.async_result {
            Some(AsyncType::Stream(ty)) => lines.push(format!(
                "Each element of the stream is a block containing a `{}`",
                c_type(state, &world, ty)
            )),
            Some(AsyncType::Future(ty)) => lines.push(format!(
                "The value of the future is a block containing a `{}`",
                c_type(state, &world, ty)
            )),
            Some(ty) => async_docs(state, &world, ty, "result", &mut lines),
            None => {}
        }
        for line in lines {
            uwriteln!(self.src.h_fns, "// {line}");
        }
    }
}

/// Describes the blocks inside of `value`
fn async_docs(
    state: &SharedMemory,
    world: &str,
    ty: &AsyncType,
    value: &str,
    lines: &mut Vec<String>,
) {
    match ty {
        AsyncType::Stream(ty) => lines.push(format!(
            "Each element of `{value}` is a block containing a `{}`",
            c_type(state, world, ty)
        )),
        AsyncType::Future(ty) => lines.push(format!(
            "The value of `{value}` is a block containing a `{}`",
            c_type(state, world, ty)
        )),
        AsyncType::Option(ty) => async_docs(state, world, ty, &format!("{value}.val"), lines),
        AsyncType::Result(ok, err) => {
            for (name, ty) in [("ok", ok), ("err", err)] {
                if let Some(ty) = ty {
                    async_docs(state, world, ty, &format!("{value}.val.{name}"), lines);
                }
            }
        }
        AsyncType::Tuple(types) => {
            for (i, ty) in types.iter().enumerate() {
                async_docs(state, world, ty, &format!("{value}.f{i}"), lines);
            }
        }
        AsyncType::Other(_) => {}
    }
}

/// Is this the interface which has to precede [`C::define_shared_memory`]?
pub(crate) fn is_exchange(resolve: &Resolve, id: InterfaceId) -> bool {
    resolve.id_of(id).as_deref() == Some(EXCHANGE)
}

/// Is this the interface which has to precede [`C::define_topics`]?
pub(crate) fn is_pub_sub(resolve: &Resolve, id: InterfaceId) -> bool {
    resolve.id_of(id).as_deref() == Some(PUB_SUB)
}
