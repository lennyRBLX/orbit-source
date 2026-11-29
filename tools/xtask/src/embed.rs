use crate::dependencies::write;
use anyhow::{Context, Result, ensure};
use flate2::{Compression, GzBuilder};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    fs,
    io::Write as _,
    path::Path,
};
use walkdir::WalkDir;

fn json(path: impl AsRef<Path>) -> Result<Value> {
    Ok(serde_json::from_slice(
        &fs::read(path.as_ref()).with_context(|| format!("read {}", path.as_ref().display()))?,
    )?)
}

fn header(name: &str, contents: &str) -> Result<()> {
    write(
        &Path::new("build/generated").join(name),
        contents.as_bytes(),
    )
}

fn array(out: &mut String, symbol: &str, data: &[u8]) {
    write!(out, "static const unsigned char {symbol}[] = {{").unwrap();
    for (i, byte) in data.iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        write!(out, "{byte}").unwrap();
    }
    out.push_str("};\n");
}

fn literal(text: &str) -> String {
    let mut out = String::from("\"");
    for b in text.bytes() {
        match b {
            32..=126 if b != b'"' && b != b'\\' => out.push(char::from(b)),
            _ => write!(out, "\\{b:03o}").unwrap(),
        }
    }
    out.push('"');
    out
}

pub fn launcher() -> Result<()> {
    let port = json("config/network.json")?["httpPort"]
        .as_u64()
        .filter(|p| (1024..=65535).contains(p))
        .context("invalid httpPort")?;
    let mut manifest = json("launcher/sce_sys/param.json")?;
    manifest["deeplinkUri"] = format!("http://127.0.0.1:{port}/").into();
    let mut out = String::new();
    array(
        &mut out,
        "launcher_manifest",
        (serde_json::to_string_pretty(&manifest)? + "\n").as_bytes(),
    );
    array(
        &mut out,
        "launcher_icon",
        &fs::read("launcher/sce_sys/icon0.png")?,
    );
    header("launcher.h", &out)?;
    header(
        "network.h",
        &format!(
            "#ifndef ORBIT_NETWORK_H\n#define ORBIT_NETWORK_H\n#define ORBIT_HTTP_PORT {port}\n#endif\n"
        ),
    )
}

pub fn messages() -> Result<()> {
    let mut tables = BTreeMap::new();
    for entry in fs::read_dir("i18n")? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            let lang = path
                .file_stem()
                .unwrap()
                .to_str()
                .context("invalid language filename")?;
            if lang != "en" {
                tables.insert(lang.to_string(), json(path)?);
            }
        }
    }
    let pattern = Regex::new(r#"MESSAGE\("((?:[^"\\]|\\.)*)"\)"#)?;
    let source = fs::read_to_string("backend/notify.c")?;
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for capture in pattern.captures_iter(&source) {
        let english = capture.get(1).unwrap().as_str();
        if seen.insert(english) {
            let values = tables
                .values()
                .map(|table| {
                    table[english]
                        .as_str()
                        .map(literal)
                        .unwrap_or_else(|| "NULL".into())
                })
                .collect::<Vec<_>>();
            rows.push(format!("{{{},{{{}}}}}", literal(english), values.join(",")));
        }
    }
    let langs = tables
        .keys()
        .map(|k| literal(k))
        .collect::<Vec<_>>()
        .join(",");
    header(
        "messages.h",
        &format!(
            "#ifndef ORBIT_MESSAGES_H\n#define ORBIT_MESSAGES_H\n#include <stddef.h>\n#define ORBIT_MESSAGE_LANGUAGES {}\nstatic const char *const orbit_message_languages[ORBIT_MESSAGE_LANGUAGES] = {{{langs}}};\nstatic const struct {{ const char *english; const char *text[ORBIT_MESSAGE_LANGUAGES]; }} orbit_messages[] = {{{}}};\n#endif\n",
            tables.len(),
            rows.join(",")
        ),
    )
}

pub fn assets() -> Result<()> {
    let dist = Path::new("dist");
    ensure!(
        dist.join("index.html").is_file(),
        "build the UI before embedding dist"
    );
    let hashed = Regex::new(r"^assets/[^/]+-[A-Za-z0-9_-]{8}\.[A-Za-z0-9]+$")?;
    let mut paths = WalkDir::new(dist)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort_by(|a, b| a.path().cmp(b.path()));
    let mut out =
        String::from("#ifndef ORBIT_ASSETS_H\n#define ORBIT_ASSETS_H\n#include <stddef.h>\n");
    let mut rows = Vec::new();
    for entry in paths.into_iter().filter(|e| e.file_type().is_file()) {
        let path = entry.path();
        let rel = path
            .strip_prefix(dist)?
            .to_str()
            .context("asset filename is not UTF-8")?;
        ensure!(
            rel != "data/manifest.json" && !rel.ends_with(".pb.gz"),
            "catalogue input cannot be embedded as a UI asset: {rel}"
        );
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let data = fs::read(path)?;
        let mut packed = Vec::new();
        if matches!(ext, "js" | "mjs" | "css" | "html" | "svg" | "json" | "txt") {
            let mut encoder = GzBuilder::new()
                .mtime(0)
                .write(&mut packed, Compression::best());
            encoder.write_all(&data)?;
            encoder.finish()?;
        }
        let symbol = format!("asset_{}", rows.len());
        let storage = if !packed.is_empty() && packed.len() * 10 < data.len() * 9 {
            array(&mut out, &symbol, &packed);
            format!("NULL,{}, {symbol},sizeof({symbol})", data.len())
        } else {
            array(&mut out, &symbol, &data);
            format!("{symbol},sizeof({symbol}),NULL,0")
        };
        let mime = match ext {
            "js" | "mjs" => "text/javascript",
            _ => mime_guess::from_path(path)
                .first_raw()
                .unwrap_or("application/octet-stream"),
        };
        rows.push(format!(
            "{{{},{},{storage},{}}}",
            literal(&format!("/{rel}")),
            literal(mime),
            u8::from(hashed.is_match(rel))
        ));
    }
    out.push_str("struct orbit_asset { const char *path, *mime; const unsigned char *data; size_t size; const unsigned char *gzip; size_t gzip_size; int immutable; };\n");
    writeln!(
        out,
        "static const struct orbit_asset assets[] = {{{}}};\n#endif",
        rows.join(",")
    )?;
    header("assets.h", &out)?;
    println!("Embedded {} UI assets", rows.len());
    Ok(())
}

pub fn ca() -> Result<()> {
    let pem = fs::read_to_string(".deps/cacert.pem")?;
    header(
        "ca.h",
        &format!("static const char orbit_ca[] = {};\n", literal(&pem)),
    )
}
