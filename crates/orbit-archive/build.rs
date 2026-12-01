use std::{env, fs, path::PathBuf};

#[path = "../../tools/notification_messages.rs"]
mod notification_messages;

fn main() {
    if env::var_os("CARGO_FEATURE_BACKEND").is_none() {
        return;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    generate_notifications(&root);
    let backend = root.join("backend");
    generate_metadata(&backend);
    let fields = backend.join("release_fields.h");
    let orbit = backend.join("orbit.h");
    for path in [&fields, &orbit] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let orbit = fs::read_to_string(orbit).expect("read native Release constants");
    let version = orbit
        .lines()
        .find_map(|line| line.strip_prefix("#define ORBIT_VERSION "))
        .and_then(|value| value.strip_prefix('"')?.strip_suffix('"'))
        .expect("ORBIT_VERSION string literal");
    println!("cargo:rustc-env=ORBIT_BACKEND_VERSION={version}");
    generate_state_job(&backend, &orbit);
    let game_id_cap = orbit
        .lines()
        .find_map(|line| line.strip_prefix("#define ORBIT_GAME_ID_CAP "))
        .expect("ORBIT_GAME_ID_CAP")
        .parse::<usize>()
        .expect("numeric ORBIT_GAME_ID_CAP");

    let mut rust =
        String::from("#[repr(C)]\n#[derive(Clone, Copy)]\npub(super) struct Release {\n");
    for line in fs::read_to_string(fields)
        .expect("read native Release fields")
        .lines()
    {
        let Some((kind, args)) = line.split_once('(') else {
            continue;
        };
        let (args, _) = args
            .split_once(')')
            .expect("Release field closing parenthesis");
        let (first, second) = args.split_once(',').expect("two Release field arguments");
        let (first, second) = (first.trim(), second.trim());
        let (name, ty) = match kind {
            "RELEASE_TEXT" => {
                let size = if second == "ORBIT_GAME_ID_CAP" {
                    game_id_cap
                } else {
                    second
                        .parse::<usize>()
                        .expect("numeric Release text length")
                };
                (first, format!("[std::ffi::c_char; {size}]"))
            }
            "RELEASE_SCALAR" => {
                let ty = match first {
                    "bool" => "bool",
                    "int64_t" => "i64",
                    "unsigned" => "std::ffi::c_uint",
                    "int" => "std::ffi::c_int",
                    _ => panic!("unknown Release scalar {first}"),
                };
                (second, ty.to_owned())
            }
            _ => panic!("unknown Release field {kind}"),
        };
        rust.push_str(&format!("    pub(super) {name}: {ty},\n"));
    }
    rust.push_str("}\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("release.rs"),
        rust,
    )
    .expect("write Rust Release declaration");
}

fn generate_notifications(root: &std::path::Path) {
    for path in [
        "config/notification-messages.json",
        "i18n",
        "tools/notification_messages.rs",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("notification_messages.rs"),
        notification_messages::render(root).expect("read Orbit notification translations"),
    )
    .expect("write Rust notification translations");
}

fn generate_metadata(backend: &std::path::Path) {
    let fields = backend.join("remote_metadata_fields.h");
    let header = backend.join("remote_sources.h");
    for path in [&fields, &header] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let header = fs::read_to_string(header).expect("read remote source limits");
    let limit = header
        .lines()
        .find_map(|line| line.strip_prefix("#define METADATA_REQUEST_LIMIT "))
        .expect("METADATA_REQUEST_LIMIT")
        .parse::<usize>()
        .expect("numeric METADATA_REQUEST_LIMIT");
    let mut status = format!(
        "pub(super) const REQUEST_LIMIT: usize = {limit};\n#[repr(C)]\n#[derive(Clone, Copy, PartialEq, Eq)]\n#[allow(dead_code)]\npub(super) enum Status {{\n"
    );
    let mut record =
        String::from("#[repr(C)]\n#[derive(Clone, Copy)]\npub(super) struct FileMetadata {\n");
    for line in fs::read_to_string(fields)
        .expect("read provider metadata ABI")
        .lines()
    {
        let Some((declaration, args)) = line.split_once('(') else {
            continue;
        };
        let (args, _) = args
            .split_once(')')
            .expect("metadata declaration closing parenthesis");
        let args: Vec<_> = args.split(',').map(str::trim).collect();
        if let ("METADATA_STATUS", [_, name, id]) = (declaration, args.as_slice()) {
            status.push_str(&format!("    {name} = {id},\n"));
            continue;
        }
        let (native, name, length) = match (declaration, args.as_slice()) {
            ("METADATA_FIELD", [native, name]) => (*native, *name, None),
            ("METADATA_ARRAY", [native, name, length]) => (*native, *name, Some(length)),
            _ => panic!("invalid metadata declaration {line}"),
        };
        let ty = match native {
            "RemoteMetadataStatus" => "Status",
            "unsigned" => "std::ffi::c_uint",
            "long" => "std::ffi::c_long",
            "bool" => "bool",
            "int64_t" => "i64",
            "char" => "std::ffi::c_char",
            _ => panic!("unknown metadata type {native}"),
        };
        let ty = length.map_or_else(|| ty.to_owned(), |length| format!("[{ty}; {length}]"));
        record.push_str(&format!("    pub(super) {name}: {ty},\n"));
    }
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("remote_metadata.rs"),
        format!("{status}}}\n{record}}}\n"),
    )
    .expect("write Rust provider metadata declarations");
}

fn generate_state_job(backend: &std::path::Path, orbit: &str) {
    let fields = backend.join("state_job_fields.h");
    println!("cargo:rerun-if-changed={}", fields.display());
    let max_ranges = orbit
        .lines()
        .find_map(|line| line.strip_prefix("#define ORBIT_MAX_RANGES "))
        .expect("ORBIT_MAX_RANGES")
        .parse::<usize>()
        .expect("numeric ORBIT_MAX_RANGES");
    let mut job = String::from(
        "#[repr(C)]\npub(super) struct StateJob {\n    pub(super) release: *const Release,\n    pub(super) replacement: StateReplacement,\n",
    );
    let mut replacement = String::from("#[repr(C)]\npub(super) struct StateReplacement {\n");
    let scalar = |name| match name {
        "bool" => "bool",
        "int" => "std::ffi::c_int",
        "unsigned" | "uint32_t" => "u32",
        "uint64_t" => "u64",
        "int64_t" => "i64",
        "double" => "f64",
        _ => panic!("unknown state job scalar {name}"),
    };
    for line in fs::read_to_string(fields)
        .expect("read state job fields")
        .lines()
    {
        let Some((kind, args)) = line.split_once('(') else {
            continue;
        };
        let args: Vec<_> = args
            .trim_end_matches(')')
            .split(',')
            .map(str::trim)
            .collect();
        let output = if kind.starts_with("STATE_PLAN_") {
            &mut replacement
        } else {
            &mut job
        };
        let (field, ty) = match args.as_slice() {
            [name, width] if kind.ends_with("_TEXT") => {
                (*name, format!("[std::ffi::c_char; {width}]"))
            }
            [native, name] if kind.ends_with("_SCALAR") => (*name, scalar(native).to_owned()),
            [native, name, "ORBIT_MAX_RANGES"] if kind == "STATE_ARRAY" => {
                (*name, format!("[{}; {max_ranges}]", scalar(native)))
            }
            _ => panic!("invalid state job field {line}"),
        };
        output.push_str(&format!("    pub(super) {field}: {ty},\n"));
    }
    job.push_str("}\n");
    replacement.push_str("}\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("state_job.rs"),
        format!("{replacement}{job}"),
    )
    .expect("write Rust state job declarations");
}
