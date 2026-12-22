use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const CATALOG: &[&str] = &[
    "art",
    "catalog",
    "catalog_archive",
    "catalog_view",
    "debrid",
    "notify_access",
    "queue",
    "queue_storage_access",
    "queue_link_access",
    "state",
    "state_access",
    "storage_access",
    "trust_store",
];
const LIBRARY: &[&str] = &[
    "library_catalog_access",
    "library_replacement",
    "library_verify",
    "notify_access",
    "state_access",
    "storage_access",
    "files",
];
const HEADERS: &[&str] = &[
    "catalog_archive",
    "catalog_view",
    "debrid",
    "files",
    "library_replacement",
    "library_versions",
    "links",
    "packages",
    "remote_sources",
];

fn main() {
    let catalog = env::var_os("CARGO_FEATURE_CATALOG").is_some();
    let library = env::var_os("CARGO_FEATURE_LIBRARY").is_some();
    if !catalog && !library {
        return;
    }
    assert!(
        !(catalog && library),
        "build each fixture separately so its mocks link independently"
    );

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut cc = cc::Build::new();
    let includes = [
        "backend",
        ".deps/cjson",
        ".deps/host/include",
        "build/generated",
    ];
    let mut bindings = bindgen::Builder::default()
        .derive_default(false)
        .layout_tests(false)
        .generate_comments(false)
        .allowlist_type("^(Orbit|Job|Release|LibraryReplacement|CatalogBody|RemoteFileMetadata|RemoteMetadataStatus|cJSON|stat)$")
        .allowlist_function("^(cJSON_.*|curl_global_(init|cleanup)|art_.*|catalog_.*|copy_text|files_remove_game_at|game_version_get|json_text|jobs_json_locked|library_.*|pegasus_entry_to_release|provider_capture_url|provider_torbox_url|pspkg_enable_test_origin|release_(find_into_locked|json)|remote_.*|state_(load|save_locked))$")
        .allowlist_var("^(orbit|CURL_GLOBAL_DEFAULT|PADRINO_SOURCE|PSPKG_PS5_SOURCE)$")
        .clang_arg("-std=c11")
        .clang_args(["-DORBIT_DESKTOP", "-D_DEFAULT_SOURCE"]);
    for include in includes {
        let include = root.join(include);
        cc.include(&include);
        bindings = bindings.clang_arg(format!("-I{}", include.display()));
    }
    cc.flag("-std=c11")
        .define("ORBIT_DESKTOP", None)
        .define("_DEFAULT_SOURCE", None);
    if catalog {
        cc.define("ORBIT_TEST", None);
        bindings = bindings.clang_arg("-DORBIT_TEST");
    }
    if library {
        // The Library fixture supplies deterministic catalog and provider facts
        // while exercising the production Library workflow and its validation.
        cc.define(
            "remote_library_filename_locked",
            "orbit_fixture_library_filename_locked",
        )
        .define(
            "remote_link_missing_locked",
            "orbit_fixture_link_missing_locked",
        )
        .define(
            "catalog_archive_game_for_title_locked",
            "orbit_fixture_catalog_game_for_title_locked",
        )
        .define(
            "catalog_archive_detail_locked",
            "orbit_fixture_catalog_detail_locked",
        );
    }
    if cfg!(target_os = "macos") {
        let sdk = command_output("xcrun", &["--show-sdk-path"]);
        bindings = bindings.clang_args(["-isysroot", &sdk, "-D_DARWIN_C_SOURCE"]);
        cc.define("_DARWIN_C_SOURCE", None)
            .define("st_atim", "st_atimespec")
            .define("st_mtim", "st_mtimespec")
            .define("st_ctim", "st_ctimespec");
        {
            let openssl = PathBuf::from(command_output("brew", &["--prefix", "openssl@3"]));
            let include = openssl.join("include");
            cc.include(&include);
            bindings = bindings.clang_arg(format!("-I{}", include.display()));
            println!(
                "cargo:rustc-link-search=native={}",
                openssl.join("lib").display()
            );
        }
    }

    for source in if catalog { CATALOG } else { LIBRARY } {
        let path = root.join(format!("backend/{source}.c"));
        println!("cargo:rerun-if-changed={}", path.display());
        cc.file(path);
    }
    cc.file(root.join(".deps/cjson/cJSON.c"))
        .opt_level(2)
        .flag_if_supported("-ffunction-sections")
        .flag_if_supported("-fdata-sections")
        .flag_if_supported("-Wno-misleading-indentation")
        .compile("orbit_fixture_backend");

    if catalog {
        for library in ["curl", "crypto", "z"] {
            println!("cargo:rustc-link-lib={library}");
        }
    }
    for input in ["backend", ".deps/cjson", "build/generated"] {
        println!("cargo:rerun-if-changed={}", root.join(input).display());
    }
    let mut wrapper = String::from("#include <sys/stat.h>\n");
    for header in HEADERS {
        wrapper.push_str(&format!("#include \"{header}.h\"\n"));
    }
    bindings
        .header_contents("orbit_fixture.h", &wrapper)
        .generate()
        .expect("generate host ABI from Orbit headers")
        .write_to_file(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("bindings.rs"))
        .expect("write host fixture ABI");
}

fn command_output(executable: &str, args: &[&str]) -> String {
    let result = Command::new(executable)
        .args(args)
        .output()
        .expect("locate native headers");
    assert!(
        result.status.success(),
        "{executable} failed to locate native headers"
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}
