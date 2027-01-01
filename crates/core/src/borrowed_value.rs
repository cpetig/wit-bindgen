//! Support for `borrow<T>` of a value (instead of a resource) as the result of a method.
use crate::wit_parser::*;
use std::collections::HashMap;

/// Replace `borrow<T>` by an owned copy `T`. The caller can't tell the difference, except for the
/// speed: it promises to drop the result before the resource, but it doesn't have to.
///
/// Functions which pass the value as a lease in shared memory don't contain `borrow<T>` any more when
/// this is called, see [`crate::shared_memory`].
pub(crate) fn replace_by_copies(resolve: &mut Resolve) {
    let mut copies = HashMap::new();
    for (id, ty) in resolve.types.iter() {
        if let TypeDefKind::Borrow(value) = ty.kind {
            copies.insert(id, value);
        }
    }
    if copies.is_empty() {
        return;
    }
    // `type name = borrow<T>` becomes `type name = T`
    for (id, value) in copies.iter() {
        resolve.types[*id].kind = match value {
            Type::Id(value) if resolve.types[*value].name.is_none() => {
                resolve.types[*value].kind.clone()
            }
            value => TypeDefKind::Type(*value),
        };
    }
    copies.retain(|id, _| resolve.types[*id].name.is_none());

    // an anonymous type would be a second one of the same kind, so refer to the original
    let replace = |ty: &mut Type| {
        if let Type::Id(id) = ty {
            *ty = copies.get(id).copied().unwrap_or(*ty);
        }
    };
    for (_, ty) in resolve.types.iter_mut() {
        match &mut ty.kind {
            TypeDefKind::Type(ty)
            | TypeDefKind::Option(ty)
            | TypeDefKind::List(ty)
            | TypeDefKind::FixedLengthList(ty, _) => replace(ty),
            TypeDefKind::Map(key, value) => {
                replace(key);
                replace(value);
            }
            TypeDefKind::Result(r) => r.ok.iter_mut().chain(&mut r.err).for_each(replace),
            TypeDefKind::Tuple(t) => t.types.iter_mut().for_each(replace),
            TypeDefKind::Record(r) => r.fields.iter_mut().for_each(|f| replace(&mut f.ty)),
            TypeDefKind::Variant(v) => {
                (v.cases.iter_mut())
                    .filter_map(|c| c.ty.as_mut())
                    .for_each(replace);
            }
            // rejected by the parser
            TypeDefKind::Future(_) | TypeDefKind::Stream(_) => {}
            TypeDefKind::Resource
            | TypeDefKind::Handle(_)
            | TypeDefKind::Flags(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Borrow(_)
            | TypeDefKind::Unknown => {}
        }
    }
    // only methods can have such a result
    let interfaces = resolve.interfaces.iter_mut();
    let functions = interfaces.flat_map(|(_, i)| i.functions.values_mut());
    let worlds = resolve.worlds.iter_mut();
    let items = worlds.flat_map(|(_, w)| w.imports.values_mut().chain(w.exports.values_mut()));
    let direct = items.filter_map(|item| match item {
        WorldItem::Function(f) => Some(f),
        _ => None,
    });
    for function in functions.chain(direct) {
        function.result.iter_mut().for_each(replace);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(body: &str) -> (Resolve, InterfaceId) {
        let mut resolve = Resolve::default();
        let pkg = resolve
            .push_str(
                "test.wit",
                &format!("package a:b; interface i {{ {body} }}"),
            )
            .unwrap();
        replace_by_copies(&mut resolve);
        let interface = resolve.packages[pkg].interfaces["i"];
        (resolve, interface)
    }

    fn result(resolve: &Resolve, interface: InterfaceId, name: &str) -> Type {
        let functions = &resolve.interfaces[interface].functions;
        functions[name].result.unwrap()
    }

    fn kind(resolve: &Resolve, ty: Type) -> &TypeDefKind {
        match ty {
            Type::Id(id) => &resolve.types[id].kind,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn results_of_methods() {
        let (resolve, i) = resolve(
            "resource r {
                text: func() -> borrow<string>;
                %list: func() -> borrow<list<u8>>;
                same: func() -> list<u8>;
                unchanged: func(other: borrow<r>) -> u32;
            }",
        );
        assert_eq!(result(&resolve, i, "[method]r.text"), Type::String);
        let list = result(&resolve, i, "[method]r.list");
        assert!(matches!(kind(&resolve, list), TypeDefKind::List(Type::U8)));
        // not a second type
        assert_eq!(list, result(&resolve, i, "[method]r.same"));
        // a handle is something else
        let parameter = resolve.interfaces[i].functions["[method]r.unchanged"].params[1].ty;
        assert!(matches!(
            kind(&resolve, parameter),
            TypeDefKind::Handle(Handle::Borrow(_))
        ));
    }

    #[test]
    fn names() {
        let (resolve, i) = resolve(
            "record item { name: string }
            type items = borrow<list<item>>;
            type one = borrow<item>;
            resource r { all: func() -> items; first: func() -> one; }",
        );
        let all = result(&resolve, i, "[method]r.all");
        assert!(matches!(kind(&resolve, all), TypeDefKind::List(_)));
        // an alias of the record
        let first = result(&resolve, i, "[method]r.first");
        let TypeDefKind::Type(item) = kind(&resolve, first) else {
            panic!("{first:?}")
        };
        assert!(matches!(kind(&resolve, *item), TypeDefKind::Record(_)));
        for (_, ty) in resolve.types.iter() {
            assert!(ty.name.is_none() || !matches!(ty.kind, TypeDefKind::Borrow(_)));
        }
    }
}
