//! Pass values in shared memory blocks instead of copying them between linear memories.
//!
//! This is the language independent part of the `shared_memory` option of the generators. For the
//! selected functions every parameter containing a `list` or `string` becomes a `borrow<lease>`: read
//! access to a block of the caller. For a result containing one the caller hands over an
//! empty block as the last argument, and the callee returns a block with the result. This can be any block:
//! the callee can keep the one of the caller for a later call.
//!
//! ```wit
//! process: func(readings: list<reading>, limit: u32) -> list<string>;
//! // becomes
//! process: func(readings: borrow<lease>, limit: u32, result-buffer: memory-block)
//!     -> result<memory-block, overflow>;
//! ```
//!
//! `overflow` returns an unused block with the size which would be sufficient, before the callee does
//! anything else. So the generated caller can repeat the call with a larger block. This isn't possible for
//! functions which take ownership of a handle, stream or future: these return just a `memory-block`
//! (see [`TypedFunction::repeatable`]).
//!
//! A method returning `borrow<T>` doesn't create a new value, it provides read access to one which belongs
//! to the resource. So there is no need for a block of the caller:
//!
//! ```wit
//! latest: func() -> borrow<list<f32>>;
//! // becomes
//! latest: func() -> lease;
//! ```
//!
//! A parameter or result of type `stream<T>`, with a `T` containing a `list` or `string`, becomes a
//! `stream<lease>`. Each element is a block of its own, so several subscribers can share it:
//!
//! ```wit
//! subscribe: func() -> stream<list<reading>>;
//! // becomes
//! subscribe: func() -> stream<lease>;
//! ```
//!
//! The same applies to a `future<T>`, and if they (or `borrow<T>`) are a part of an `option`, `result` or
//! `tuple` which doesn't need memory itself.
//!
//! The generators for Rust, C and C++ print types and functions on top of the changed
//! signatures, see the module of the same name in each of them.
//!
//! The component model doesn't have a canonical option for this (yet), so [`apply`] changes the
//! signatures in the `Resolve` before anything gets generated. As a consequence the type of the
//! component changes: both sides have to select the same functions, otherwise they don't compose.
//!
//! Inside of a block values are laid out as by the canonical ABI (with 32 bit pointers), except
//! that the pointers of lists and strings are relative to their own position. The data of
//! different lists must not overlap, and the pointer of an empty one is ignored. The crate `flat`
//! has the types to access this layout in Rust.

use crate::{dealias, wit_parser::*};
use anyhow::{Result, anyhow, bail};
use heck::*;
use indexmap::{IndexMap, IndexSet};
use std::collections::{HashMap, HashSet};

/// The host interface providing `memory-block` and `lease`
pub const EXCHANGE: &str = "test:shm/exchange";
/// Optional: a component managing a pool of blocks and sending them to several subscribers. If a world
/// imports this the generators for C++ and C add a typed `Topic` to it.
pub const PUB_SUB: &str = "test:shm/pub-sub";
/// Functions which are directly inside of the world, this is how the options select them
const ROOT: &str = "$root";
/// Import and export are different functions, even if they have the same name
const ROOT_IMPORT: &str = "import $root";
const ROOT_EXPORT: &str = "export $root";
const BLOCK: &str = "memory-block";
const LEASE: &str = "lease";
const RETURNED: &str = "returned";
/// The crate `flat` has a separate type for each size
const MAX_TUPLE: usize = 16;
/// These are part of the size of a type, so this keeps the size of usual ones below 4 GiB
const MAX_FIXED: u32 = 1 << 20;

/// Original types of a function which uses shared memory
#[derive(Clone)]
pub struct TypedFunction {
    /// `Some` for each parameter passed in a memory block (without the block for the result)
    pub params: Vec<Option<Type>>,
    /// `Some` if the callee creates the result in a block, which then belongs to the caller
    pub result: Option<Type>,
    /// `Some` for each parameter with a `stream` or `future` of leases
    pub leased_params: Vec<Option<LeasedType>>,
    /// The same for the result, this also includes borrowed values
    pub leased_result: Option<LeasedType>,
    /// Can the caller repeat the call with a larger block for the result? No if it takes ownership of
    /// an argument, these are gone after the call.
    pub repeatable: bool,
}

/// A type which contains leases, or a `stream` or `future` of them
#[derive(Clone)]
pub enum LeasedType {
    /// Each element of the stream is a block containing this type
    Stream(Type),
    /// The value is a block containing this type
    Future(Type),
    /// The value is a block containing this type, which belongs to the resource of this method
    Borrowed(Type),
    Option(Box<LeasedType>),
    Result(Option<Box<LeasedType>>, Option<Box<LeasedType>>),
    Tuple(Vec<LeasedType>),
    /// Not affected
    Other(Type),
}

impl LeasedType {
    /// The contents of the block, or of each block of a stream
    fn contents(&self) -> Option<&Type> {
        match self {
            LeasedType::Stream(ty) | LeasedType::Future(ty) | LeasedType::Borrowed(ty) => Some(ty),
            _ => None,
        }
    }

    /// Does it contain a stream or future?
    pub fn is_async(&self) -> bool {
        let mut result = false;
        self.visit(&mut |ty| {
            result |= matches!(ty, LeasedType::Stream(_) | LeasedType::Future(_));
        });
        result
    }

    /// This type and all of its parts
    fn visit<'a>(&'a self, f: &mut dyn FnMut(&'a LeasedType)) {
        f(self);
        match self {
            LeasedType::Option(ty) => ty.visit(f),
            LeasedType::Result(ok, err) => ok.iter().chain(err).for_each(|ty| ty.visit(f)),
            LeasedType::Tuple(types) => types.iter().for_each(|ty| ty.visit(f)),
            LeasedType::Stream(_)
            | LeasedType::Future(_)
            | LeasedType::Borrowed(_)
            | LeasedType::Other(_) => {}
        }
    }

    /// Update the types which aren't affected. Exported interfaces get their own types after
    /// [`apply`], `current` is the one from the changed signature.
    fn refresh(&mut self, resolve: &Resolve, current: &Type) {
        if let LeasedType::Other(ty) = self {
            *ty = *current;
            return;
        }
        let Type::Id(id) = current else { return };
        match (self, &resolve.types[dealias(resolve, *id)].kind) {
            (LeasedType::Option(ty), TypeDefKind::Option(current)) => ty.refresh(resolve, current),
            (LeasedType::Result(ok, err), TypeDefKind::Result(current)) => {
                for (ty, current) in [(ok, &current.ok), (err, &current.err)] {
                    if let (Some(ty), Some(current)) = (ty, current) {
                        ty.refresh(resolve, current);
                    }
                }
            }
            (LeasedType::Tuple(types), TypeDefKind::Tuple(current)) => {
                for (ty, current) in types.iter_mut().zip(&current.types) {
                    ty.refresh(resolve, current);
                }
            }
            _ => {}
        }
    }

    /// The type as seen by the component model. `created` are the new types of this interface: equal types
    /// have to be the same one, as for the ones created by the parser.
    fn rewrite(&self, resolve: &mut Resolve, handles: Handles, created: &mut Vec<TypeId>) -> Type {
        let kind = match self {
            LeasedType::Stream(_) => return handles.stream,
            LeasedType::Future(_) => return handles.future,
            LeasedType::Borrowed(_) => return handles.lease,
            LeasedType::Other(ty) => return *ty,
            LeasedType::Option(ty) => TypeDefKind::Option(ty.rewrite(resolve, handles, created)),
            LeasedType::Result(ok, err) => {
                let mut case = |ty: &Option<Box<LeasedType>>| {
                    ty.as_ref().map(|ty| ty.rewrite(resolve, handles, created))
                };
                TypeDefKind::Result(Result_ {
                    ok: case(ok),
                    err: case(err),
                })
            }
            LeasedType::Tuple(types) => {
                let types = types.iter().map(|ty| ty.rewrite(resolve, handles, created));
                let types = types.collect();
                TypeDefKind::Tuple(Tuple { types })
            }
        };
        let existing = created.iter().find(|id| resolve.types[**id].kind == kind);
        Type::Id(match existing {
            Some(id) => *id,
            None => {
                let id = resolve.types.alloc(anonymous(kind));
                created.push(id);
                id
            }
        })
    }
}

impl TypedFunction {
    /// All types which are the contents of a whole block
    fn contents(&self) -> Vec<&Type> {
        let mut contents: Vec<_> = (self.params.iter().chain([&self.result]).flatten()).collect();
        self.visit_leased(&mut |ty| contents.extend(ty.contents()));
        contents
    }

    fn visit_leased<'a>(&'a self, f: &mut dyn FnMut(&'a LeasedType)) {
        let types = self.leased_params.iter().chain([&self.leased_result]);
        types.flatten().for_each(|ty| ty.visit(f));
    }

    /// Is this parameter of the changed signature the buffer for the result?
    pub fn is_result_buffer(&self, param: usize) -> bool {
        self.result.is_some() && param == self.params.len()
    }
}

/// Where a function is defined
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Container {
    Interface(InterfaceId),
    Import(WorldId),
    Export(WorldId),
}

impl Container {
    fn functions(self, resolve: &Resolve) -> Vec<Function> {
        let direct = |items: &IndexMap<WorldKey, WorldItem>| {
            let functions = items.values().filter_map(|item| match item {
                WorldItem::Function(f) => Some(f.clone()),
                _ => None,
            });
            functions.collect()
        };
        match self {
            Container::Interface(id) => {
                let functions = resolve.interfaces[id].functions.values();
                functions.cloned().collect()
            }
            Container::Import(id) => direct(&resolve.worlds[id].imports),
            Container::Export(id) => direct(&resolve.worlds[id].exports),
        }
    }

    fn function_mut<'a>(self, resolve: &'a mut Resolve, name: &str) -> &'a mut Function {
        let items = match self {
            Container::Interface(id) => return &mut resolve.interfaces[id].functions[name],
            Container::Import(id) => &mut resolve.worlds[id].imports,
            Container::Export(id) => &mut resolve.worlds[id].exports,
        };
        let function = items.values_mut().find_map(|item| match item {
            WorldItem::Function(f) if f.name == name => Some(f),
            _ => None,
        });
        function.expect("found by `functions`")
    }
}

pub struct SharedMemory {
    /// by interface (see [`ROOT_IMPORT`] and [`ROOT_EXPORT`]) and function name
    funcs: HashMap<(String, String), TypedFunction>,
    /// unmodified copy, the types above refer to it
    pub resolve: Resolve,
    /// Types with a name (`record`, `variant`, `enum` and `flags`) which need a flat counterpart,
    /// sorted: a type follows the ones it contains
    pub named: IndexSet<TypeId>,
}

/// Change the signatures of the functions selected by `filters`: "all", interfaces
/// (`a:b/c@1.0.0`) or single functions (`a:b/c@1.0.0#d`). The functions directly inside of the
/// world belong to an interface named `$root`. `None` if there is nothing to do.
pub fn apply(
    filters: &[String],
    resolve: &mut Resolve,
    world: WorldId,
) -> Result<Option<SharedMemory>> {
    if filters.is_empty() {
        return Ok(None);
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
    let (block, lease, returned) = (find(BLOCK)?, find(LEASE)?, find(RETURNED)?);

    let mut state = SharedMemory {
        funcs: HashMap::new(),
        resolve: replace_maps(resolve.clone()),
        named: IndexSet::new(),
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

    // the name for the filters, the key for `funcs`
    let mut items = vec![
        (
            ROOT.to_string(),
            ROOT_IMPORT.to_string(),
            Container::Import(world),
        ),
        (
            ROOT.to_string(),
            ROOT_EXPORT.to_string(),
            Container::Export(world),
        ),
    ];
    {
        let world = &resolve.worlds[world];
        let mut seen = HashSet::new();
        for (key, item) in world.imports.iter().chain(world.exports.iter()) {
            match item {
                // an interface can be both imported and exported
                WorldItem::Interface { id, .. } if *id != exchange && seen.insert(*id) => {
                    let name = resolve.name_world_key(key);
                    items.push((name.clone(), name, Container::Interface(*id)));
                }
                _ => {}
            }
        }
    }
    let mut changed = HashSet::new();
    for (interface, key, id) in items {
        // one type of each kind for the whole interface
        let mut handles = None;
        let mut own_block = None;
        let mut created = Vec::new();
        for func in id.functions(&state.resolve) {
            let name = func.name.clone();
            if !selects(&interface, &name) {
                continue;
            }
            let typed = state
                .typed_function(&func)
                .map_err(|e| e.context(format!("`{interface}#{name}` can't use shared memory")))?;
            let Some(typed) = typed else { continue };
            for ty in typed.contents() {
                collect_named(&state.resolve, ty, &mut state.named);
            }
            let handles = match handles {
                Some(handles) => handles,
                None => {
                    let lease = import_type(resolve, id, LEASE, lease)?;
                    let mut alloc = |kind| Type::Id(resolve.types.alloc(anonymous(kind)));
                    let own = alloc(TypeDefKind::Handle(Handle::Own(lease)));
                    *handles.insert(Handles {
                        borrow: alloc(TypeDefKind::Handle(Handle::Borrow(lease))),
                        lease: own,
                        stream: alloc(TypeDefKind::Stream(Some(own))),
                        future: alloc(TypeDefKind::Future(Some(own))),
                    })
                }
            };
            let result = match typed.result {
                Some(_) => {
                    let own = match own_block {
                        Some(own) => own,
                        None => {
                            let block = import_type(resolve, id, BLOCK, block)?;
                            let own = TypeDefKind::Handle(Handle::Own(block));
                            *own_block.insert(Type::Id(resolve.types.alloc(anonymous(own))))
                        }
                    };
                    let result = match typed.repeatable {
                        true => Type::Id(import_type(resolve, id, RETURNED, returned)?),
                        false => own,
                    };
                    Some((own, result))
                }
                None => None,
            };
            rewrite(resolve, id, &name, &typed, handles, result, &mut created);
            changed.insert(id);
            state.funcs.insert((key.clone(), name), typed);
        }
    }
    if let Some(i) = (0..filters.len()).find(|i| !used.contains(i)) {
        bail!(
            "unused `shared_memory` selector `{}`: no interface or function of this world matches \
             (`$root` selects the functions directly inside of the world)",
            filters[i]
        );
    }
    if state.funcs.is_empty() {
        return Ok(None);
    }

    // The changed interfaces refer to the exchange, so it has to be imported before them. This
    // applies to all worlds, not just the current one, to keep `resolve` valid.
    let key = WorldKey::Interface(exchange);
    for (id, world) in resolve.worlds.iter_mut() {
        let affected = changed.contains(&Container::Import(id))
            || changed.contains(&Container::Export(id))
            || (world.imports.values().chain(world.exports.values())).any(|item| {
                matches!(item, WorldItem::Interface { id, .. }
                    if changed.contains(&Container::Interface(*id)))
            });
        if affected {
            let item = world.imports.shift_remove(&key);
            let item = item.unwrap_or_else(|| WorldItem::Interface {
                id: exchange,
                stability: Default::default(),
                external_id: None,
                docs: Default::default(),
                span: Default::default(),
            });
            world.imports.shift_insert(0, key.clone(), item);
        }
    }
    Ok(Some(state))
}

/// The canonical ABI defines `map<K, V>` as a `list<tuple<K, V>>`, so there is no need for an own
/// layout. This only affects the types of the contents, `map` in other functions doesn't change.
fn replace_maps(mut resolve: Resolve) -> Resolve {
    let maps: Vec<_> = (resolve.types.iter())
        .filter_map(|(id, ty)| match ty.kind {
            TypeDefKind::Map(key, value) => Some((id, vec![key, value])),
            _ => None,
        })
        .collect();
    for (id, types) in maps {
        let entry = anonymous(TypeDefKind::Tuple(Tuple { types }));
        let entry = resolve.types.alloc(entry);
        resolve.types[id].kind = TypeDefKind::List(Type::Id(entry));
    }
    resolve
}

/// The equivalent of `use test:shm/exchange.{name}`
fn import_type(
    resolve: &mut Resolve,
    container: Container,
    name: &str,
    original: TypeId,
) -> Result<TypeId> {
    let key = WorldKey::Name(name.to_string());
    let (existing, owner) = match container {
        Container::Interface(id) => (
            resolve.interfaces[id].types.get(name).copied(),
            TypeOwner::Interface(id),
        ),
        // exported functions use the imported types as well
        Container::Import(id) | Container::Export(id) => (
            match resolve.worlds[id].imports.get(&key) {
                Some(WorldItem::Type { id, .. }) => Some(*id),
                Some(_) => bail!("the world already imports something else named `{name}`"),
                None => None,
            },
            TypeOwner::World(id),
        ),
    };
    if let Some(id) = existing {
        if dealias(resolve, id) != original {
            bail!("there already is a different type named `{name}`");
        }
        return Ok(id);
    }
    let id = resolve.types.alloc(TypeDef {
        name: Some(name.to_string()),
        owner,
        ..anonymous(TypeDefKind::Type(Type::Id(original)))
    });
    match container {
        Container::Interface(interface) => {
            let types = &mut resolve.interfaces[interface].types;
            types.insert(name.to_string(), id);
        }
        Container::Import(world) | Container::Export(world) => {
            // the functions follow the types
            let imports = &mut resolve.worlds[world].imports;
            let position = (imports.values())
                .position(|item| matches!(item, WorldItem::Function(_)))
                .unwrap_or(imports.len());
            let span = Default::default();
            imports.shift_insert(position, key, WorldItem::Type { id, span });
        }
    }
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

/// Types which replace the original ones
#[derive(Clone, Copy)]
struct Handles {
    /// `borrow<lease>`
    borrow: Type,
    /// `own<lease>`
    lease: Type,
    /// `stream<lease>`
    stream: Type,
    /// `future<lease>`
    future: Type,
}

fn rewrite(
    resolve: &mut Resolve,
    container: Container,
    name: &str,
    typed: &TypedFunction,
    handles: Handles,
    // the additional parameter and the changed result
    result: Option<(Type, Type)>,
    created: &mut Vec<TypeId>,
) {
    let mut rewrite =
        |ty: &Option<LeasedType>| ty.as_ref().map(|ty| ty.rewrite(resolve, handles, created));
    let leased_params: Vec<_> = typed.leased_params.iter().map(&mut rewrite).collect();
    let leased_result = rewrite(&typed.leased_result);
    let func = container.function_mut(resolve, name);
    for (param, ty) in func.params.iter_mut().zip(&typed.params) {
        if ty.is_some() {
            param.ty = handles.borrow;
        }
    }
    for (param, ty) in func.params.iter_mut().zip(leased_params) {
        param.ty = ty.unwrap_or(param.ty);
    }
    func.result = leased_result.or(func.result);
    if let Some((buffer, returned)) = result {
        let mut name = "result-buffer".to_string();
        while func.params.iter().any(|p| p.name == name) {
            name.push_str("-out");
        }
        func.params.push(Param {
            name,
            ty: buffer,
            span: Default::default(),
        });
        func.result = Some(returned);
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
        // Even a value of a fixed size can be large, and the author of the interface wants to lend it
        TypeDefKind::Borrow(_) => true,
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

/// Does a parameter of this type take ownership of a handle?
fn takes_handles(resolve: &Resolve, ty: &Type) -> bool {
    let id = match ty {
        Type::ErrorContext => return true,
        Type::Id(id) => *id,
        _ => return false,
    };
    let any = |ty: &Option<Type>| ty.as_ref().is_some_and(|ty| takes_handles(resolve, ty));
    match &resolve.types[id].kind {
        // a resource without `borrow` is an owned one
        TypeDefKind::Resource
        | TypeDefKind::Handle(Handle::Own(_))
        | TypeDefKind::Future(_)
        | TypeDefKind::Stream(_) => true,
        TypeDefKind::Type(ty)
        | TypeDefKind::Option(ty)
        | TypeDefKind::List(ty)
        | TypeDefKind::FixedLengthList(ty, _)
        | TypeDefKind::Borrow(ty) => takes_handles(resolve, ty),
        TypeDefKind::Map(key, value) => {
            takes_handles(resolve, key) || takes_handles(resolve, value)
        }
        TypeDefKind::Result(r) => any(&r.ok) || any(&r.err),
        TypeDefKind::Record(r) => r.fields.iter().any(|f| takes_handles(resolve, &f.ty)),
        TypeDefKind::Tuple(t) => t.types.iter().any(|ty| takes_handles(resolve, ty)),
        TypeDefKind::Variant(v) => v.cases.iter().any(|c| any(&c.ty)),
        TypeDefKind::Handle(Handle::Borrow(_))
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
        TypeDefKind::FixedLengthList(ty, count) => {
            if *count > MAX_FIXED {
                bail!("lists with a fixed length of more than {MAX_FIXED} are not implemented");
            }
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
        TypeDefKind::Tuple(t) => {
            if t.types.len() > MAX_TUPLE {
                bail!("tuples with more than {MAX_TUPLE} elements are not implemented");
            }
            t.types
                .iter()
                .try_for_each(|ty| check_supported(resolve, ty))
        }
        TypeDefKind::Variant(v) => v.cases.iter().try_for_each(|c| {
            c.ty.iter().try_for_each(|ty| {
                check_supported(resolve, ty).map_err(|e| e.context(format!("case `{}`", c.name)))
            })
        }),
        TypeDefKind::Enum(_) => Ok(()),
        TypeDefKind::Flags(f) => {
            if f.flags.len() > 32 {
                bail!("more than 32 flags are not implemented");
            }
            Ok(())
        }
        // The index of a handle is only valid in the table of one component. The host would have
        // to know the type of the contents to transfer it.
        kind @ (TypeDefKind::Handle(_) | TypeDefKind::Future(_) | TypeDefKind::Stream(_)) => bail!(
            "`{}` inside of shared memory: handles can't be transferred without the host",
            kind.as_str()
        ),
        TypeDefKind::Borrow(_) => bail!(
            "`borrow<T>` of a value inside of a list, record or variant is not implemented, \
             only directly or inside of `option`, `result` and `tuple`"
        ),
        kind => bail!(
            "`{}` has no flat representation (not implemented)",
            kind.as_str()
        ),
    }
}

fn collect_named(resolve: &Resolve, ty: &Type, named: &mut IndexSet<TypeId>) {
    let Type::Id(id) = ty else { return };
    if named.contains(id) {
        return;
    }
    match &resolve.types[*id].kind {
        TypeDefKind::Type(ty)
        | TypeDefKind::List(ty)
        | TypeDefKind::Option(ty)
        | TypeDefKind::FixedLengthList(ty, _) => collect_named(resolve, ty, named),
        TypeDefKind::Result(r) => [&r.ok, &r.err]
            .into_iter()
            .flatten()
            .for_each(|ty| collect_named(resolve, ty, named)),
        TypeDefKind::Tuple(t) => (t.types.iter()).for_each(|ty| collect_named(resolve, ty, named)),
        TypeDefKind::Record(r) => {
            for field in r.fields.iter() {
                collect_named(resolve, &field.ty, named);
            }
            named.insert(*id);
        }
        TypeDefKind::Variant(v) => {
            for ty in v.cases.iter().filter_map(|c| c.ty.as_ref()) {
                collect_named(resolve, ty, named);
            }
            named.insert(*id);
        }
        TypeDefKind::Enum(_) | TypeDefKind::Flags(_) => {
            named.insert(*id);
        }
        _ => {}
    }
}

impl SharedMemory {
    /// `None` if there is nothing to pass in shared memory
    fn typed_function(&self, func: &Function) -> Result<Option<TypedFunction>> {
        // the contents of a block, or the type containing blocks
        let to_block = |ty: &Type| -> Result<(Option<Type>, Option<LeasedType>)> {
            if !needs_memory(&self.resolve, ty) {
                return Ok((None, None));
            }
            if let Some(ty) = self.async_type(ty)? {
                return Ok((None, Some(ty)));
            }
            check_supported(&self.resolve, ty)?;
            Ok((Some(*ty), None))
        };
        let (mut params, mut leased_params) = (Vec::new(), Vec::new());
        for param in func.params.iter() {
            let (block, async_) = to_block(&param.ty)
                .map_err(|e| e.context(format!("parameter `{}`", param.name)))?;
            params.push(block);
            leased_params.push(async_);
        }
        let (result, leased_result) = match &func.result {
            Some(ty) => to_block(ty).map_err(|e| e.context("result"))?,
            None => (None, None),
        };
        let typed = TypedFunction {
            params,
            result,
            leased_params,
            leased_result,
            repeatable: !(func.params.iter()).any(|p| takes_handles(&self.resolve, &p.ty)),
        };
        if typed.contents().is_empty() {
            return Ok(None);
        }
        match func.kind {
            FunctionKind::Freestanding
            | FunctionKind::AsyncFreestanding
            | FunctionKind::Method(_)
            | FunctionKind::AsyncMethod(_)
            | FunctionKind::Static(_)
            | FunctionKind::AsyncStatic(_)
            | FunctionKind::Constructor(_) => {}
            _ => bail!("getters and setters are not implemented"),
        }
        Ok(Some(typed))
    }

    /// `None` if there is nothing to replace by a lease, or if it is inside of a type which has to be in
    /// shared memory itself. The latter is an error of `check_supported`.
    fn async_type(&self, ty: &Type) -> Result<Option<LeasedType>> {
        if !needs_memory(&self.resolve, ty) {
            return Ok(None);
        }
        let Type::Id(id) = ty else { return Ok(None) };
        // without anything to replace the type remains, as long as it doesn't need memory
        let mut found = false;
        let mut part = |ty: &Type| -> Result<Option<LeasedType>> {
            Ok(match self.async_type(ty)? {
                Some(ty) => {
                    found = true;
                    Some(ty)
                }
                None if needs_memory(&self.resolve, ty) => None,
                None => Some(LeasedType::Other(*ty)),
            })
        };
        let result = match &self.resolve.types[dealias(&self.resolve, *id)].kind {
            TypeDefKind::Stream(Some(ty)) => {
                check_supported(&self.resolve, ty).map_err(|e| e.context("stream"))?;
                return Ok(Some(LeasedType::Stream(*ty)));
            }
            TypeDefKind::Future(Some(ty)) => {
                check_supported(&self.resolve, ty).map_err(|e| e.context("future"))?;
                return Ok(Some(LeasedType::Future(*ty)));
            }
            TypeDefKind::Borrow(ty) => {
                check_supported(&self.resolve, ty).map_err(|e| e.context("borrow"))?;
                return Ok(Some(LeasedType::Borrowed(*ty)));
            }
            TypeDefKind::Option(ty) => part(ty)?.map(|ty| LeasedType::Option(Box::new(ty))),
            TypeDefKind::Result(r) => {
                // the inner `None`: this case doesn't have a payload
                let mut case = |ty: &Option<Type>| -> Result<Option<Option<Box<LeasedType>>>> {
                    Ok(match ty {
                        Some(ty) => part(ty)?.map(|ty| Some(Box::new(ty))),
                        None => Some(None),
                    })
                };
                match (case(&r.ok)?, case(&r.err)?) {
                    (Some(ok), Some(err)) => Some(LeasedType::Result(ok, err)),
                    _ => None,
                }
            }
            TypeDefKind::Tuple(t) => {
                let types: Vec<_> = t.types.iter().map(part).collect::<Result<_>>()?;
                let types: Option<Vec<_>> = types.into_iter().collect();
                types.map(LeasedType::Tuple)
            }
            _ => None,
        };
        Ok(result.filter(|_| found))
    }

    /// The original types of a function whose signature got changed. `interface` is `None` for a
    /// function directly inside of the world, only then `import` matters.
    pub fn function(
        &self,
        resolve: &Resolve,
        interface: Option<&WorldKey>,
        import: bool,
        func: &Function,
    ) -> Option<TypedFunction> {
        let interface = match interface {
            Some(key) => resolve.name_world_key(key),
            None if import => ROOT_IMPORT.to_string(),
            None => ROOT_EXPORT.to_string(),
        };
        let mut typed = self.funcs.get(&(interface, func.name.clone()))?.clone();
        for (ty, param) in typed.leased_params.iter_mut().zip(&func.params) {
            if let Some(ty) = ty {
                ty.refresh(resolve, &param.ty);
            }
        }
        if let (Some(ty), Some(result)) = (&mut typed.leased_result, &func.result) {
            ty.refresh(resolve, result);
        }
        Some(typed)
    }

    /// All types which are the contents of a whole block, without duplicates
    pub fn block_types(&self) -> IndexSet<Type> {
        let mut funcs: Vec<_> = self.funcs.iter().collect();
        // independent of the order inside of the map
        funcs.sort_by_key(|(key, _)| *key);
        (funcs.iter())
            .flat_map(|(_, f)| f.contents())
            .copied()
            .collect()
    }

    /// Is there a future of a lease?
    pub fn has_futures(&self) -> bool {
        let filter = |ty: &_| matches!(ty, LeasedType::Future(_));
        !self.leased_types(filter).is_empty()
    }

    /// Is there a stream of leases?
    pub fn has_streams(&self) -> bool {
        !self.stream_types().is_empty()
    }

    /// Is there a borrowed result?
    pub fn has_borrowed(&self) -> bool {
        let filter = |ty: &_| matches!(ty, LeasedType::Borrowed(_));
        !self.leased_types(filter).is_empty()
    }

    /// Does any function create its result in a block?
    pub fn has_results(&self) -> bool {
        self.funcs.values().any(|f| f.result.is_some())
    }

    /// The types of the elements of streams, in a stable order
    pub fn stream_types(&self) -> IndexSet<Type> {
        self.leased_types(|ty| matches!(ty, LeasedType::Stream(_)))
    }

    fn leased_types(&self, filter: fn(&LeasedType) -> bool) -> IndexSet<Type> {
        let mut funcs: Vec<_> = self.funcs.iter().collect();
        // independent of the order inside of the map
        funcs.sort_by_key(|(key, _)| *key);
        let mut result = IndexSet::new();
        for (_, f) in funcs {
            f.visit_leased(&mut |ty| result.extend(ty.contents().filter(|_| filter(ty))));
        }
        result
    }

    /// Unique name of the interface or world defining a type, in snake case
    pub fn module(&self, id: TypeId) -> String {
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
            TypeOwner::None => unreachable!("named types have an owner"),
        };
        // the separators `:/@.` become underscores as well
        name.to_snake_case()
    }

    /// Size and alignment inside of a block, as for the canonical ABI with 32 bit pointers
    pub fn size_align(&self, ty: &Type) -> (u32, u32) {
        let id = match ty {
            Type::Bool | Type::U8 | Type::S8 => return (1, 1),
            Type::U16 | Type::S16 => return (2, 2),
            Type::U32 | Type::S32 | Type::F32 | Type::Char => return (4, 4),
            Type::U64 | Type::S64 | Type::F64 => return (8, 8),
            Type::String => return (8, 4),
            Type::ErrorContext => unreachable!("rejected by check_supported"),
            Type::Id(id) => *id,
        };
        // a discriminant (of size `tag`) followed by one of the payloads
        let variant = |tag: u32, payloads: &[Option<Type>]| {
            let (size, payload_align) = (payloads.iter().flatten().map(|ty| self.size_align(ty)))
                .fold((0, 1), |a, b| (a.0.max(b.0), a.1.max(b.1)));
            let align = tag.max(payload_align);
            let end = tag.next_multiple_of(payload_align) + size;
            (end.next_multiple_of(align), align)
        };
        let sequence = |types: &mut dyn Iterator<Item = &Type>| {
            let (size, align) = types.fold((0u32, 1), |(pos, max), ty| {
                let (size, align) = self.size_align(ty);
                (pos.next_multiple_of(align) + size, max.max(align))
            });
            (size.next_multiple_of(align), align)
        };
        match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => self.size_align(ty),
            TypeDefKind::List(_) => (8, 4),
            TypeDefKind::FixedLengthList(ty, count) => {
                let (size, align) = self.size_align(ty);
                (size.saturating_mul(*count), align)
            }
            TypeDefKind::Option(ty) => variant(1, &[Some(*ty)]),
            TypeDefKind::Result(r) => variant(1, &[r.ok, r.err]),
            TypeDefKind::Record(r) => sequence(&mut r.fields.iter().map(|f| &f.ty)),
            TypeDefKind::Tuple(t) => sequence(&mut t.types.iter()),
            TypeDefKind::Variant(v) => {
                let payloads: Vec<_> = v.cases.iter().map(|c| c.ty).collect();
                variant(self.tag_size(id), &payloads)
            }
            TypeDefKind::Enum(_) | TypeDefKind::Flags(_) => {
                let size = self.tag_size(id);
                (size, size)
            }
            _ => unreachable!("rejected by check_supported"),
        }
    }

    /// Description of a type for the host, which checks the contents of a block. This is similar to
    /// the binary format of component model types, but nested types are included in place and
    /// there are no names. The module `schema` of the crate `flat` defines the format.
    pub fn schema(&self, ty: &Type) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_schema(ty, &mut out);
        out
    }

    fn write_schema(&self, ty: &Type, out: &mut Vec<u8>) {
        fn number(out: &mut Vec<u8>, mut value: usize) {
            while value >= 0x80 {
                out.push(value as u8 | 0x80);
                value >>= 7;
            }
            out.push(value as u8);
        }
        let optional = |ty: &Option<Type>, out: &mut Vec<u8>| {
            out.push(ty.is_some() as u8);
            if let Some(ty) = ty {
                self.write_schema(ty, out);
            }
        };
        let id = match ty {
            Type::Bool => return out.push(0x7f),
            Type::S8 => return out.push(0x7e),
            Type::U8 => return out.push(0x7d),
            Type::S16 => return out.push(0x7c),
            Type::U16 => return out.push(0x7b),
            Type::S32 => return out.push(0x7a),
            Type::U32 => return out.push(0x79),
            Type::S64 => return out.push(0x78),
            Type::U64 => return out.push(0x77),
            Type::F32 => return out.push(0x76),
            Type::F64 => return out.push(0x75),
            Type::Char => return out.push(0x74),
            Type::String => return out.push(0x73),
            Type::ErrorContext => unreachable!("rejected by check_supported"),
            Type::Id(id) => *id,
        };
        match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => self.write_schema(ty, out),
            TypeDefKind::List(ty) => {
                out.push(0x70);
                self.write_schema(ty, out);
            }
            TypeDefKind::FixedLengthList(ty, count) => {
                out.push(0x67);
                self.write_schema(ty, out);
                number(out, *count as usize);
            }
            TypeDefKind::Option(ty) => {
                out.push(0x6b);
                self.write_schema(ty, out);
            }
            TypeDefKind::Result(r) => {
                out.push(0x6a);
                optional(&r.ok, out);
                optional(&r.err, out);
            }
            TypeDefKind::Record(r) => {
                out.push(0x72);
                number(out, r.fields.len());
                r.fields.iter().for_each(|f| self.write_schema(&f.ty, out));
            }
            // the layout is the same as for a record
            TypeDefKind::Tuple(t) => {
                out.push(0x72);
                number(out, t.types.len());
                t.types.iter().for_each(|ty| self.write_schema(ty, out));
            }
            TypeDefKind::Variant(v) => {
                out.push(0x71);
                number(out, v.cases.len());
                v.cases.iter().for_each(|c| optional(&c.ty, out));
            }
            TypeDefKind::Enum(e) => {
                out.push(0x6d);
                number(out, e.cases.len());
            }
            TypeDefKind::Flags(f) => {
                out.push(0x6e);
                number(out, f.flags.len());
            }
            _ => unreachable!("rejected by check_supported"),
        }
    }

    /// Size of the number which identifies the case of a `variant` or `enum`, or stores `flags`
    pub fn tag_size(&self, id: TypeId) -> u32 {
        let int = match &self.resolve.types[id].kind {
            TypeDefKind::Variant(v) => v.tag(),
            TypeDefKind::Enum(e) => e.tag(),
            TypeDefKind::Flags(f) => match f.repr() {
                FlagsRepr::U8 => Int::U8,
                FlagsRepr::U16 => Int::U16,
                FlagsRepr::U32(_) => Int::U32,
            },
            _ => unreachable!("not a named type with a tag"),
        };
        match int {
            Int::U8 => 1,
            Int::U16 => 2,
            Int::U32 | Int::U64 => 4,
        }
    }

    /// Is every bit pattern a valid value? Then there is nothing to check before reading it.
    pub fn always_valid(&self, ty: &Type) -> bool {
        match ty {
            Type::Bool | Type::Char | Type::String | Type::ErrorContext => false,
            Type::Id(id) => match &self.resolve.types[*id].kind {
                TypeDefKind::Type(ty) | TypeDefKind::FixedLengthList(ty, _) => {
                    self.always_valid(ty)
                }
                TypeDefKind::Record(r) => r.fields.iter().all(|f| self.always_valid(&f.ty)),
                TypeDefKind::Tuple(t) => t.types.iter().all(|ty| self.always_valid(ty)),
                _ => false,
            },
            _ => true,
        }
    }
}
