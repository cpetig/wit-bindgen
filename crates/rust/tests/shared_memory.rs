//! The `shared_memory` option: signatures and error messages. Compiling and running the
//! generated code needs a host providing `test:shm/exchange`.

use wit_bindgen_core::{Files, WorldGenerator, wit_parser::Resolve};

const SHM: &str = "
    package test:shm;
    interface exchange {
        resource memory-block { constructor(size: u32); }
        resource lease;
        record overflow { unused: memory-block, required: u32 }
        type returned = result<memory-block, overflow>;
    }
";

fn generate_with(shm: &str, wit: &str, filter: &str) -> Result<String, String> {
    let mut resolve = Resolve::default();
    if !shm.is_empty() {
        resolve.push_str("shm.wit", shm).unwrap();
    }
    let pkg = resolve
        .push_str("test.wit", wit)
        .map_err(|e| format!("{e:#}"))?;
    let mut world = resolve.select_world(&[pkg], Some("w")).unwrap();
    let mut generator = wit_bindgen_rust::Opts {
        shared_memory: vec![filter.to_string()],
        generate_all: true,
        format: true,
        stubs: true,
        ..Default::default()
    }
    .build();
    let mut files = Files::default();
    generator.apply_resolve_options(&mut resolve, &mut world);
    generator
        .generate(&mut resolve, world, &mut files)
        .map_err(|e| format!("{e:#}"))?;
    let (_, contents) = files.iter().next().unwrap();
    Ok(String::from_utf8(contents.to_vec()).unwrap())
}

fn generate(body: &str, filter: &str) -> Result<String, String> {
    generate_with(SHM, &format!("package a:b@1.0.0; {body}"), filter)
}

fn function(signature: &str) -> Result<String, String> {
    generate(
        &format!(
            "interface i {{ resource r; enum e {{ x }} f: {signature}; }}
             world w {{ import i; export i; }}"
        ),
        "all",
    )
}

#[test]
fn import_and_export() {
    let src = function("func(l: list<u8>, n: u32) -> string").unwrap();
    let src = src.split_whitespace().collect::<String>();
    // depends on the line breaks of rustfmt
    let src = src.replace(",)", ")").replace(",>", ">");
    let text = "wasm_shm::flat::String<u32>";
    let list = "wasm_shm::flat::Vec<u8,u32>";
    let result = "::core::result::Result<wasm_shm::";
    for expected in [
        format!(
            "pubfnf(l:&wasm_shm::Block<{list}>,n:u32,result_buffer:&wasm_shm::Pool)\
             ->{result}Owned<{text}>,wasm_shm::CallError>"
        ),
        format!(
            "fnf(l:wasm_shm::Input<'_,{list}>,n:u32,result_buffer:wasm_shm::Output<{text}>)\
             ->{result}Reply<{text}>,wasm_shm::CallError>"
        ),
        "usewasm_shmas__with_name0;".to_string(),
    ] {
        assert!(src.contains(&expected), "`{expected}` not found in {src}");
    }
}

/// The caller can't repeat a call which consumed a handle, so there is no way to ask for a larger
/// buffer
#[test]
fn repeatable() {
    for (signature, repeatable) in [
        ("func(r: borrow<r>, s: string) -> string", true),
        ("async func(n: u32) -> string", true),
        ("func(r: own<r>) -> string", false),
        ("func(s: stream<string>) -> string", false),
        ("func(f: option<future<u8>>) -> string", false),
    ] {
        let src = function(signature).unwrap();
        let src = src.split_whitespace().collect::<String>();
        assert_eq!(src.contains("loop{"), repeatable, "{signature}: {src}");
        assert_eq!(
            src.contains("wasm_shm::Reply<"),
            repeatable,
            "{signature}: {src}"
        );
    }
}

fn method(signature: &str) -> Result<String, String> {
    generate(
        &format!(
            "interface i {{ resource r {{ f: {signature}; }} }} world w {{ import i; export i; }}"
        ),
        "all",
    )
}

#[test]
fn borrowed_results() {
    let src = method("func() -> borrow<list<u8>>").unwrap();
    let src = src.split_whitespace().collect::<String>();
    for expected in [
        // no longer than the resource
        "pubfnf(&self)->wasm_shm::Borrowed<'_,wasm_shm::flat::Vec<u8,u32>>{",
        "fnf(&self)->wasm_shm::Block<wasm_shm::flat::Vec<u8,u32>>;",
    ] {
        assert!(src.contains(expected), "`{expected}` not found in {src}");
    }
    let error = method("func() -> borrow<list<r>>").unwrap_err();
    assert!(error.contains("a value which contains handles"), "{error}");
}

/// Compiling and using them is a part of <https://github.com/cpetig/wasm-shm-test>
#[test]
fn all_kinds_of_types() {
    let src = generate(
        "interface i {
            enum e { x, y }
            flags f9 { a, b, c, d, e, f, g, h, i }
            variant v { none, some(tuple<e, list<f9>>) }
            f: func(l: list<v>);
        }
        world w { import i; }",
        "all",
    )
    .unwrap();
    for expected in [
        "pub enum E {",
        "pub struct F9(u16);",
        "pub enum VCase<'a> {",
        "wasm_shm::flat::Tuple2<",
        "impl wasm_shm::flat::Flat for V {",
    ] {
        assert!(src.contains(expected), "`{expected}` not found in {src}");
    }
}

#[test]
fn streams() {
    let src = function("func(s: stream<string>, n: stream<u8>) -> stream<list<u8>>").unwrap();
    let src = src.split_whitespace().collect::<Vec<_>>().join(" ");
    for expected in [
        "pub fn f( s: wasm_shm::Stream<wasm_shm::flat::String<u32>>, \
         n: wit_bindgen::rt::async_support::StreamReader<u8>, ) \
         -> wasm_shm::Stream<wasm_shm::flat::Vec<u8, u32>>",
        "fn f( s: wasm_shm::Stream<wasm_shm::flat::String<u32>>, \
         n: wit_bindgen::rt::async_support::StreamReader<u8>, ) \
         -> wasm_shm::Stream<wasm_shm::flat::Vec<u8, u32>>;",
    ] {
        assert!(src.contains(expected), "`{expected}` not found in {src}");
    }
    let src = generate(
        "interface i { type t = stream<string>; f: func() -> t; } world w { export i; }",
        "all",
    );
    assert!(src.unwrap().contains("wasm_shm::Stream<"));
}

#[test]
fn futures_and_nested() {
    let src = function(
        "func(s: tuple<stream<string>, option<future<string>>, u32>)
            -> result<future<list<u8>>, u8>",
    );
    let src = src.unwrap().split_whitespace().collect::<String>();
    // depends on the line breaks of rustfmt
    let src = src.replace(",)", ")").replace(",>", ">");
    let ty = "(wasm_shm::Stream<wasm_shm::flat::String<u32>>,\
        ::core::option::Option<wasm_shm::Future<wasm_shm::flat::String<u32>>>,u32)";
    let ret = "::core::result::Result<wasm_shm::Future<wasm_shm::flat::Vec<u8,u32>>,u8>";
    let expected = format!("fnf(s:{ty})->{ret}");
    // import, trait and stub
    assert_eq!(src.matches(&expected).count(), 3, "{expected}\n{src}");
}

#[test]
fn functions_without_lists_are_unchanged() {
    let src = function("func(n: u32, r: borrow<r>) -> option<u32>").unwrap();
    assert!(!src.contains("wasm_shm"), "{src}");
}

#[test]
fn selecting() {
    let wit = "interface i { f: func(s: string); g: func(s: string); } world w { import i; }";
    let src = generate(wit, "a:b/i@1.0.0#f").unwrap();
    assert!(src.contains("__shared_memory_f"));
    assert!(!src.contains("__shared_memory_g"));
    let src = generate(wit, "a:b/i@1.0.0").unwrap();
    assert!(src.contains("__shared_memory_g"));
    let error = generate(wit, "a:b/i@1.0.0#h").unwrap_err();
    assert!(error.contains("unused `shared_memory` selector"), "{error}");
    // functions of the world
    let wit = "interface i { f: func(s: string); }
        world w { import i; import g: func(s: string); export g: func(s: list<u8>); }";
    let src = generate(wit, "$root#g").unwrap();
    assert!(src.contains("__shared_memory_g(") && src.contains("__shared_memory_g<"));
    assert!(!src.contains("__shared_memory_f"));
    assert!(src.contains("wasm_shm::Block<wasm_shm::flat::String<u32>>"));
    assert!(src.contains("wasm_shm::Input<'_, wasm_shm::flat::Vec<u8, u32>>"));
    let src = generate(wit, "a:b/i@1.0.0").unwrap();
    assert!(!src.contains("__shared_memory_g"));
}

#[test]
fn inline_interface() {
    let wit = "world w {
        import i: interface { record len { len: string } f: func(l: list<len>); }
    }";
    let src = generate(wit, "i").unwrap();
    assert!(src.contains("flat_types::i::Len"), "{src}");
    // doesn't collide with the inherent method of flat::View
    assert!(src.contains("fn len_(&self)"), "{src}");
}

#[test]
fn unsupported() {
    for (signature, expected) in [
        ("func(l: list<own<r>>)", "`own` inside of shared memory"),
        (
            "func() -> stream<stream<string>>",
            "`stream` inside of shared memory",
        ),
        (
            "func() -> future<option<future<string>>>",
            "`future` inside of shared memory",
        ),
        (
            "func() -> tuple<stream<string>, string>",
            "`stream` inside of shared memory",
        ),
        (
            "func(l: list<stream<string>>)",
            "`stream` inside of shared memory",
        ),
        (
            "func(l: list<list<u8, 4000000>>)",
            "fixed length of more than",
        ),
    ] {
        let error = function(signature).unwrap_err();
        assert!(error.contains(expected), "{signature}: {error}");
        assert!(error.contains("a:b/i@1.0.0#f"), "{signature}: {error}");
    }
    // the new resource can't be next to a text in shared memory
    let error = constructor("constructor(s: string) -> result<r, string>").unwrap_err();
    assert!(error.contains("`own` inside of shared memory"), "{error}");
}

fn constructor(signature: &str) -> Result<String, String> {
    let wit = format!(
        "interface i {{ resource r {{ {signature}; }} }} world w {{ import i; export i; }}"
    );
    let src = generate(&wit, "all")?;
    Ok(src.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[test]
fn constructors() {
    let block = "s: &wasm_shm::Block<wasm_shm::flat::String<u32>>";
    let input = "s: wasm_shm::Input<'_, wasm_shm::flat::String<u32>>";
    for (signature, result) in [
        ("constructor(s: string)", "Self"),
        (
            "constructor(s: string) -> result<r, u8>",
            "::core::result::Result<Self, u8>",
        ),
    ] {
        let src = constructor(signature).unwrap();
        let src = src.replace(&format!("new({block})"), &format!("new( {block}, )"));
        let src = src.replace(&format!("new({input})"), &format!("new( {input}, )"));
        let src = src
            .replace("Self: Sized,", "Self: Sized")
            .replace("Sized {", "Sized;");
        for expected in [
            // rustfmt splits the longer one into several lines
            format!("pub fn new( {block}, ) -> {result} {{"),
            format!("fn new( {input}, ) -> {result} where Self: Sized"),
        ] {
            assert!(src.contains(&expected), "`{expected}` not found in {src}");
        }
    }
}

#[test]
fn map_and_fixed_length() {
    let src = function("func(m: map<string, list<list<u16, 3>, 2>>)").unwrap();
    let src = src.split_whitespace().collect::<String>();
    let expected =
        "wasm_shm::flat::Vec<wasm_shm::flat::Tuple2<wasm_shm::flat::String<u32>,[[u16;3];2]>,u32>";
    assert!(src.replace(",>", ">").contains(expected), "{src}");
}

#[test]
fn missing_exchange() {
    let wit = "package a:b; interface i { f: func(s: string); } world w { import i; }";
    let error = generate_with("", wit, "all").unwrap_err();
    assert!(error.contains("test:shm/exchange"), "{error}");
}

/// Without shared memory the caller gets a copy
#[test]
fn borrowed_results_are_copied() {
    let wit = "interface i { resource r { f: func() -> borrow<list<u8>>; } f: func(l: list<u8>); }
        world w { import i; export i; }";
    let src = generate(wit, "a:b/i@1.0.0#f").unwrap();
    assert!(src.contains("fn f(&self) -> _rt::Vec<u8>"), "{src}");
    assert!(!src.contains("Borrowed"), "{src}");
}
