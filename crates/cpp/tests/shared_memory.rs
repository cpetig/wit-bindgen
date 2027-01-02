//! The `--shared-memory` option of the C++ and C generators: signatures, error messages and the
//! checks of the runtime. Calling the generated functions needs a host providing
//! `test:shm/exchange`, see <https://github.com/cpetig/wasm-shm-test>.

use std::path::{Path, PathBuf};
use std::process::Command;
use wit_bindgen_core::{Files, WorldGenerator, wit_parser::Resolve};

/// The parts of the interface which are used by the runtime
const SHM: &str = "
    package test:shm;
    interface exchange {
        resource address;
        type bytes = u32;
        record memory-area { addr: address, size: bytes }
        flags attach-options { write, shared }
        enum error { no-storage, busy, wrong-size, internal, read-only, overlap, out-of-range, empty, invalid }
        record block-layout { size: bytes, valid: bytes, alignment: bytes, prefer-attach: bool }
        resource memory-block {
            constructor(size: bytes);
            attach: func(opt: attach-options) -> result<memory-area, error>;
            detach: func(consumed: bytes);
            detach-checked: func(consumed: bytes, schema: list<u8>) -> result<_, error>;
            is-checked: func(schema: list<u8>) -> bool;
            minimum-size: func() -> bytes;
            add-storage: static func(buffer: memory-area) -> result<_, error>;
            lease: func() -> result<lease, error>;
            layout: func() -> block-layout;
            released: async func();
            read: func(dest: memory-area) -> result<_, error>;
            clear: func() -> result<_, error>;
        }
        resource lease {
            clone: func() -> lease;
            attach: func() -> result<memory-area, error>;
            detach: func();
            read: func(dest: memory-area) -> result<_, error>;
            is-checked: func(schema: list<u8>) -> bool;
            minimum-size: func() -> bytes;
            layout: func() -> block-layout;
        }
        record overflow { unused: memory-block, required: bytes }
        type returned = result<memory-block, overflow>;
    }
    interface pub-sub {
        use exchange.{memory-block, lease, bytes, error};
        resource publisher {
            constructor(elements: u32, element-size: bytes);
            get-stream: func(queue: u32) -> stream<lease>;
            allocate: async func() -> memory-block;
            publish: async func(value: memory-block) -> result<_, error>;
            forward: async func(value: lease);
        }
    }
";
const WIT: &str = include_str!("shared_memory/test.wit");

fn cpp(filter: &str) -> Box<dyn WorldGenerator> {
    let mut opts = wit_bindgen_cpp::Opts::default();
    opts.shared_memory = vec![filter.to_string()];
    opts.build(None)
}

fn c_opts(filter: &str) -> wit_bindgen_c::Opts {
    wit_bindgen_c::Opts {
        shared_memory: vec![filter.to_string()],
        ..Default::default()
    }
}

fn generate(mut generator: Box<dyn WorldGenerator>, shm: &str, wit: &str) -> Result<Files, String> {
    let mut resolve = Resolve::default();
    if !shm.is_empty() {
        resolve.push_str("shm.wit", shm).unwrap();
    }
    let pkg = resolve.push_str("test.wit", wit).unwrap();
    let mut world = resolve.select_world(&[pkg], Some("w")).unwrap();
    let mut files = Files::default();
    generator.apply_resolve_options(&mut resolve, &mut world);
    generator
        .generate(&mut resolve, world, &mut files)
        .map_err(|e| format!("{e:#}"))?;
    Ok(files)
}

fn header(files: &Files, name: &str) -> String {
    let (_, contents) = files.iter().find(|(n, _)| *n == name).unwrap();
    let text = String::from_utf8(contents.to_vec()).unwrap();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[track_caller]
fn assert_contains(src: &str, expected: &[&str]) {
    for expected in expected {
        assert!(src.contains(expected), "`{expected}` not found in {src}");
    }
}

#[test]
fn signatures_cpp() {
    let files = generate(cpp("all"), SHM, WIT).unwrap();
    let src = header(&files, "w_cpp.h");
    let item = "::flat_types::a_b_i_1_0_0::Item";
    let result = "wit::flat::Result<wit::flat::List<wit::flat::String>, wit::flat::String>";
    let shm = "::test::shm::exchange";
    assert_contains(
        &src,
        &[
            &format!(
                "std::expected<{shm}::Owned<{result}>, wit::shm::CallError> \
                 F(const {shm}::Block<wit::flat::List<{item}>> & l, uint32_t n, \
                 {shm}::Pool & result_buffer);"
            ),
            &format!(
                "std::expected<{shm}::Reply<{result}>, wit::shm::CallError> \
                 F({shm}::Input<wit::flat::List<{item}>> l, uint32_t n, \
                 {shm}::Output<{result}> result_buffer);"
            ),
            &format!("wit::Task<std::expected<{shm}::Owned<{item}>, wit::shm::CallError>> G("),
            "std::optional<uint32_t> Unchanged(uint32_t n, ",
            "wit::flat::Result<void, void> done;",
        ],
    );
    assert!(files.iter().any(|(name, _)| name == "wit_shm.h"));
}

#[test]
fn signatures_c() {
    let files = generate(c_opts("all").build(), SHM, WIT).unwrap();
    let src = header(&files, "w.h");
    assert_contains(
        &src,
        &[
            "// The result is a block containing a `w_flat_result_list_string_string_t`, \
             in exchange for `result_buffer` \
             extern void a_b_i_f(w_flat_list_a_b_i_1_0_0_item_borrow_t l, uint32_t n, \
             a_b_i_own_memory_block_t result_buffer, a_b_i_returned_t *ret);",
            "void exports_a_b_i_f(w_flat_list_a_b_i_1_0_0_item_borrow_t l, uint32_t n, ",
            // more than four parameters are passed in a struct
            "typedef struct a_b_i_h_args { w_flat_string_borrow_t a; uint32_t b; \
             w_flat_string_borrow_t c; uint32_t d; w_flat_string_borrow_t e; } a_b_i_h_args_t;",
            "bool a_b_i_unchanged(uint32_t n, a_b_i_borrow_r_t r, uint32_t *ret);",
        ],
    );
}

#[test]
fn nothing_selected() {
    let none = "package a:b@1.0.0; interface i { f: func(n: u32) -> u32; } world w { import i; }";
    let files = generate(cpp("all"), SHM, none).unwrap();
    assert!(!header(&files, "w_cpp.h").contains("shm"));
    let files = generate(c_opts("all").build(), SHM, none).unwrap();
    assert!(!header(&files, "w.h").contains("shm"));
}

#[test]
fn errors() {
    let wit =
        |body: &str| format!("package a:b@1.0.0; interface i {{ {body} }} world w {{ import i; }}");
    let handles = wit("resource r; f: func(l: list<own<r>>);");
    let plain = wit("f: func(s: string);");
    for (filter, shm, wit, expected) in [
        ("all", SHM, &handles, "`own` inside of shared memory"),
        (
            "a:b/i@1.0.0#g",
            SHM,
            &plain,
            "unused `shared_memory` selector",
        ),
        ("all", "", &plain, "test:shm/exchange"),
    ] {
        for generator in [cpp(filter), c_opts(filter).build()] {
            let error = generate(generator, shm, wit).err().unwrap();
            assert!(error.contains(expected), "{error}");
        }
    }
    let mut opts = wit_bindgen_cpp::Opts::default();
    opts.shared_memory = vec!["all".to_string()];
    opts.split_interfaces = true;
    let error = generate(opts.build(None), SHM, &plain).err().unwrap();
    assert!(error.contains("--split-interfaces"), "{error}");
}

fn write(files: &Files, dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    for (name, contents) in files.iter() {
        std::fs::write(dir.join(name), contents).unwrap();
    }
}

fn run(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn temp_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(name)
}

/// Is the generated code free of warnings?
#[test]
fn compile_for_wasm() {
    compile_wit_for_wasm(WIT, "");
    compile_wit_for_wasm(STREAMS, "_streams");
    compile_wit_for_wasm(TOPICS, "_topics");
    compile_wit_for_wasm(ROOT, "_root");
    compile_wit_for_wasm(NESTED, "_nested");
    compile_wit_for_wasm(BORROWED, "_borrowed");
}

fn compile_wit_for_wasm(wit: &str, suffix: &str) {
    let Some(sdk) = std::env::var_os("WASI_SDK_PATH").map(PathBuf::from) else {
        eprintln!("skipped: WASI_SDK_PATH isn't set");
        return;
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let warnings = ["-Wall", "-Wextra", "-Werror", "-Wno-unused-parameter"];
    let dir = temp_dir(&format!("shared_memory_wasm_cpp{suffix}"));
    write(&generate(cpp("all"), SHM, wit).unwrap(), &dir);
    run(Command::new(sdk.join("bin/wasm32-wasip2-clang++"))
        .args(["-std=c++20", "-fno-exceptions", "-c"])
        .args(warnings)
        .arg("-I")
        .arg(manifest.join("test_headers"))
        .arg(dir.join("w.cpp"))
        .arg("-o")
        .arg(dir.join("w.o")));

    let default = c_opts("all");
    let unflattened = wit_bindgen_c::Opts {
        no_sig_flattening: true,
        ..default.clone()
    };
    for (name, opts) in [("c", default), ("c_unflattened", unflattened)] {
        let dir = temp_dir(&format!("shared_memory_wasm_{name}{suffix}"));
        write(&generate(opts.build(), SHM, wit).unwrap(), &dir);
        run(Command::new(sdk.join("bin/wasm32-wasip2-clang"))
            .args(["-Wc++-compat", "-c"])
            .args(warnings)
            .arg(dir.join("w.c"))
            .arg("-o")
            .arg(dir.join("w.o")));
        // the header has to work with C++ as well
        run(Command::new(sdk.join("bin/wasm32-wasip2-clang++"))
            .args(["-fsyntax-only", "-x", "c++", "-include"])
            .arg(dir.join("w.h"))
            .args(warnings)
            .arg("/dev/null"));
    }
}

/// A handle is too small for an address in a 64 bit memory. This has to be an error: the casts
/// are explicit, so the compiler doesn't warn.
#[test]
fn refuse_wasm64() {
    let Some(sdk) = std::env::var_os("WASI_SDK_PATH").map(PathBuf::from) else {
        eprintln!("skipped: WASI_SDK_PATH isn't set");
        return;
    };
    let include = sdk.join("share/wasi-sysroot/include/wasm32-wasip2");
    for (name, source, generator) in [
        ("cpp", "w.cpp", cpp("all")),
        ("c", "w.c", c_opts("all").build()),
    ] {
        let dir = temp_dir(&format!("shared_memory_wasm64_{name}"));
        write(&generate(generator, SHM, WIT).unwrap(), &dir);
        for (target, accepted) in [("wasm32", true), ("wasm64", false)] {
            // there is no C library for wasm64, the headers are sufficient
            let mut command = Command::new(sdk.join("bin/clang"));
            command.args(["-fsyntax-only", "-w", "-D__wasi__"]);
            command.arg(format!("--target={target}-unknown-unknown"));
            if name == "cpp" {
                command.args(["-std=c++20", "-fno-exceptions", "-isystem"]);
                command.arg(include.join("c++/v1")).arg("-I");
                command.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("test_headers"));
            }
            let output = command
                .arg("-isystem")
                .arg(&include)
                .arg(dir.join(source))
                .output()
                .unwrap();
            let errors = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.success(),
                accepted,
                "{name} {target}\n{errors}"
            );
            assert!(
                accepted || errors.contains("a handle can't contain an address"),
                "{name} {target}\n{errors}"
            );
        }
    }
}

/// The native variant: handles are pointers, but the layout of the data doesn't change. The calls
/// are tested by the `typed` example of <https://github.com/cpetig/wasm-shm-test>.
#[test]
fn compile_symmetric() {
    compile_wit_symmetric(WIT, "");
    compile_wit_symmetric(STREAMS, "_streams");
    compile_wit_symmetric(TOPICS, "_topics");
    // the symbols of import and export would be the same
    let root = ROOT.replace("export both:", "export second:");
    compile_wit_symmetric(&root, "_root");
    compile_wit_symmetric(NESTED, "_nested");
    compile_wit_symmetric(BORROWED, "_borrowed");
}

fn compile_wit_symmetric(wit: &str, suffix: &str) {
    if Command::new("clang++").arg("--version").output().is_err() {
        eprintln!("skipped: there is no clang++");
        return;
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let runtime = manifest.join("../symmetric_executor");
    let flags = [
        "-Wall",
        "-Wextra",
        "-Werror",
        "-Wno-unused-parameter",
        "-fPIC",
        "-c",
    ];
    for (name, async_api) in [
        ("task", wit_bindgen_cpp::AsyncApi::default()),
        ("future", wit_bindgen_cpp::AsyncApi::Future),
    ] {
        let mut opts = wit_bindgen_cpp::Opts::default();
        opts.shared_memory = vec!["all".to_string()];
        opts.symmetric = true;
        opts.async_api = async_api;
        let dir = temp_dir(&format!("shared_memory_symmetric_{name}{suffix}"));
        write(&generate(opts.build(None), SHM, wit).unwrap(), &dir);
        run(Command::new("clang++")
            .arg("-std=c++20")
            .args(flags)
            .arg("-I")
            .arg(manifest.join("test_headers"))
            .arg("-I")
            .arg(runtime.join("cpp-client"))
            .arg(dir.join("w.cpp"))
            .arg("-o")
            .arg(dir.join("w.o")));
    }
    let opts = wit_bindgen_c::Opts {
        symmetric: true,
        ..c_opts("all")
    };
    let dir = temp_dir(&format!("shared_memory_symmetric_c{suffix}"));
    write(&generate(opts.build(), SHM, wit).unwrap(), &dir);
    run(Command::new("clang")
        .args(flags)
        .arg("-I")
        .arg(runtime.join("c-client"))
        .arg(dir.join("w.c"))
        .arg("-o")
        .arg(dir.join("w.o")));
}

/// Damaged blocks, see `fuzz.cpp`. The runtime of C++ and C is compiled natively.
#[test]
fn damaged_blocks() {
    if Command::new("clang++").arg("--version").output().is_err() {
        eprintln!("skipped: there is no clang++");
        return;
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = manifest.join("tests/shared_memory");
    let dir = temp_dir("shared_memory_fuzz");
    write(&generate(cpp("all"), SHM, WIT).unwrap(), &dir);
    write(
        &generate(c_opts("all").build(), SHM, WIT).unwrap(),
        &dir.join("c"),
    );
    let sanitize = [
        "-ffunction-sections",
        "-g",
        "-O1",
        "-fsanitize=address,undefined",
        "-fno-sanitize-recover=all",
    ];
    // attributes and casts of addresses are only meant for wasm
    run(Command::new("clang")
        .args(sanitize)
        .args(["-w", "-c", "-I"])
        .arg(&dir)
        .arg(source.join("check.c"))
        .arg("-o")
        .arg(dir.join("check.o")));
    run(Command::new("clang++")
        .args(sanitize)
        .args([
            "-std=c++20",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-I",
        ])
        .arg(&dir)
        .arg("-I")
        .arg(manifest.join("test_headers"))
        .arg(source.join("fuzz.cpp"))
        .arg(dir.join("check.o"))
        // everything calling the host
        .arg("-Wl,--gc-sections")
        .arg("-o")
        .arg(dir.join("fuzz")));
    run(&mut Command::new(dir.join("fuzz")));
}

const STREAMS: &str = "package a:b@1.0.0;
    interface i { f: func(s: stream<string>) -> stream<list<u8>>; }
    world w { import i; export i; }";

/// Futures, and streams inside of other types
const NESTED: &str = "package a:b@1.0.0;
    interface i {
        resource r;
        type data = stream<list<u8>>;
        f: func(s: future<string>) -> future<result<list<u8>, string>>;
        g: func(s: tuple<data, future<string>, u32, stream<u8>>) -> tuple<data, future<result<_, string>>>;
        h: async func(s: option<future<string>>, n: u32, l: string) -> option<data>;
        k: async func(s: result<data, future<string>>) -> result<data, u32>;
        l: func(s: result<data>) -> result<option<data>>;
        m: func(r: own<r>) -> option<tuple<own<r>, data>>;
        n: func(r: borrow<r>, s: option<tuple<borrow<r>, data>>);
    }
    world w { import i; export i; }";

#[test]
fn nested() {
    let src = header(&generate(cpp("all"), SHM, NESTED).unwrap(), "w_cpp.h");
    let shm = "::test::shm::exchange";
    let data = format!("{shm}::Stream<wit::flat::List<uint8_t>>");
    let future = format!("{shm}::Future<wit::flat::String>");
    for expected in [
        format!("G(std::tuple<{data}, {future}, uint32_t, wit::StreamReader<uint8_t>> s);"),
        format!("wit::Task<std::optional<{data}>> H(std::optional<{future}> s, uint32_t n, "),
        format!("K(std::expected<{data}, {future}> s);"),
    ] {
        // the same for import and export
        assert_eq!(src.matches(&expected).count(), 2, "{expected} {src}");
    }
    let src = header(
        &generate(c_opts("all").build(), SHM, NESTED).unwrap(),
        "w.h",
    );
    assert_contains(
        &src,
        &[
            "// The value of `s` is a block containing a `w_flat_string_t` \
             // The value of the future is a block containing a `w_flat_result_list_u8_string_t`",
            "// Each element of `s.f0` is a block containing a `w_flat_list_u8_t` \
             // The value of `s.f1` is a block",
            "// The value of `s.val.err` is a block",
        ],
    );
}

/// Results which stay with the resource, and functions which can't be called a second time
const BORROWED: &str = "package a:b@1.0.0;
    interface i {
        record item { name: string, values: list<f32> }
        resource r {
            items: func() -> borrow<list<item>>;
            name: func(n: u32) -> borrow<string>;
            merge: func(other: own<r>) -> list<item>;
            convert: async func(s: stream<string>, n: u32) -> string;
        }
        again: func(r: borrow<r>) -> list<item>;
    }
    world w { import i; export i; }";

#[test]
fn borrowed_results() {
    let files = generate(cpp("all"), SHM, BORROWED).unwrap();
    let import = header(&files, "w_cpp.h");
    let class = header(&files, "exports-a-b-i-R.h");
    let shm = "::test::shm::exchange";
    let items = "wit::flat::List<::flat_types::a_b_i_1_0_0::Item>";
    assert_contains(
        &import,
        &[
            &format!("{shm}::Borrowed<{items}> Items() const;"),
            &format!("{shm}::Borrowed<wit::flat::String> Name(uint32_t n) const;"),
        ],
    );
    assert_contains(
        &class,
        &[
            &format!("{shm}::Block<{items}> Items();"),
            // this can't ask for a larger buffer
            &format!("std::expected<{shm}::Owned<{items}>, wit::shm::CallError> Merge("),
        ],
    );
    assert_contains(
        &import,
        &[&format!(
            "std::expected<{shm}::Reply<{items}>, wit::shm::CallError> Again("
        )],
    );
    let source = header(&files, "w.cpp");
    // `again` is the only call which can be repeated
    assert_eq!(source.matches("for (;;)").count(), 1, "{source}");

    let src = header(
        &generate(c_opts("all").build(), SHM, BORROWED).unwrap(),
        "w.h",
    );
    assert_contains(
        &src,
        &[
            "extern a_b_i_own_lease_t a_b_i_method_r_items(a_b_i_borrow_r_t self);",
            "a_b_i_own_memory_block_t a_b_i_method_r_merge(a_b_i_borrow_r_t self, \
             a_b_i_own_r_t other, a_b_i_own_memory_block_t result_buffer);",
            "extern void a_b_i_again(a_b_i_borrow_r_t r, a_b_i_own_memory_block_t result_buffer, \
             a_b_i_returned_t *ret);",
        ],
    );
}

/// Constructors, and functions directly inside of the world
const ROOT: &str = "package a:b@1.0.0;
    interface i {
        resource r { constructor(name: string, n: u32); get: func() -> string; }
        resource s { constructor(l: list<string>) -> result<s, u32>; }
    }
    world w {
        record item { name: string }
        import i;
        import both: func(s: string) -> u32;
        import waiting: async func(l: list<item>) -> string;
        export i;
        export both: func(s: list<item>, n: u32) -> list<item>;
        export plain: func(n: u32) -> u32;
    }";

#[test]
fn constructors_and_world_functions() {
    let files = generate(cpp("all"), SHM, ROOT).unwrap();
    let class = header(&files, "exports-a-b-i-R.h");
    let name = "::test::shm::exchange::Input<wit::flat::String> name, uint32_t n)";
    assert_contains(&class, &[&format!("R({name};"), &format!("New({name}{{")]);
    let src = header(&files, "w_cpp.h");
    let shm = "::test::shm::exchange";
    assert_contains(
        &src,
        &[
            &format!("R(const {shm}::Block<wit::flat::String> & name, uint32_t n);"),
            &format!("uint32_t Both(const {shm}::Block<wit::flat::String> & s);"),
            &format!("Both({shm}::Input<wit::flat::List<::flat_types::w::Item>> s, uint32_t n, "),
        ],
    );
    let src = header(
        &generate(c_opts("$root").build(), SHM, ROOT).unwrap(),
        "w.h",
    );
    assert_contains(
        &src,
        &[
            "uint32_t w_both(w_flat_string_borrow_t s);",
            "void exports_w_both(w_flat_list_w_item_borrow_t s, uint32_t n, ",
            // not selected
            "a_b_i_constructor_r(w_string_t *name, uint32_t n);",
        ],
    );
}

#[test]
fn streams() {
    let src = header(&generate(cpp("all"), SHM, STREAMS).unwrap(), "w_cpp.h");
    // the same for import and export
    let expected = "::test::shm::exchange::Stream<wit::flat::List<uint8_t>> \
                    F(::test::shm::exchange::Stream<wit::flat::String> s);";
    assert_eq!(src.matches(expected).count(), 2, "{src}");
    let src = header(
        &generate(c_opts("all").build(), SHM, STREAMS).unwrap(),
        "w.h",
    );
    assert_contains(
        &src,
        &[
            "// Each element of `s` is a block containing a `w_flat_string_t` \
             // Each element of the stream is a block containing a `w_flat_list_u8_t` \
             extern a_b_i_stream_own_lease_t a_b_i_f(a_b_i_stream_own_lease_t s);",
            "w_flat_string_block_t w_flat_string_from_lease(",
        ],
    );
}

/// The world of a producer imports the interface for publishing
const TOPICS: &str = "package a:b@1.0.0;
    interface i { type t = string; f: func(s: stream<string>) -> stream<list<u8>>; g: func() -> stream<t>; }
    world w { import test:shm/pub-sub; export i; }";

#[test]
fn topics() {
    let cpp_header = |wit| header(&generate(cpp("all"), SHM, wit).unwrap(), "w_cpp.h");
    let c_header = |wit| header(&generate(c_opts("all").build(), SHM, wit).unwrap(), "w.h");
    assert_contains(
        &cpp_header(TOPICS),
        &[
            "template <class T> class Topic {",
            "::test::shm::exchange::Stream<T> Subscribe(uint32_t queue) const {",
        ],
    );
    let src = c_header(TOPICS);
    for ty in ["w_flat_string", "w_flat_list_u8"] {
        // once, although there is an alias
        let new = format!("{ty}_topic_t {ty}_topic_new(uint32_t buffers, uint32_t size);");
        assert_eq!(src.matches(&new).count(), 1, "{src}");
    }
    assert_contains(
        &src,
        &[
            "w_subtask_status_t w_flat_string_topic_send(w_flat_string_topic_t topic, \
             w_flat_string_owned_t value, test_shm_pub_sub_result_void_error_t *result);",
        ],
    );
    // neither without the interface, nor without a stream
    let without_stream = TOPICS.replace("stream<", "list<");
    for wit in [STREAMS, &without_stream] {
        assert!(!cpp_header(wit).contains("class Topic"));
        assert!(!c_header(wit).contains("_topic_"));
    }
}
