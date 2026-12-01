use std::{collections::BTreeMap, error::Error, fmt::Write, fs, path::Path};

use serde_json::Value;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub fn english_messages(root: &Path) -> Result<BTreeMap<String, String>> {
    let source = fs::read(root.join("config/notification-messages.json"))?;
    Ok(serde_json::from_slice(&source)?)
}

pub fn render(root: &Path) -> Result<String> {
    let mut tables = BTreeMap::new();
    for entry in fs::read_dir(root.join("i18n"))? {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let language = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("invalid language filename")?;
        if language != "en" {
            tables.insert(
                language.to_owned(),
                serde_json::from_slice::<Value>(&fs::read(&path)?)?,
            );
        }
    }

    let mut rust = String::new();
    for (name, english) in english_messages(root)? {
        writeln!(
            rust,
            "static {name}: Message = Message {{ english: c{english:?}, localizations: &["
        )?;
        for (language, table) in &tables {
            if let Some(text) = table[&english].as_str() {
                if text.contains('\0') {
                    return Err(format!("invalid NUL in {name} ({language})").into());
                }
                writeln!(rust, "    ({language:?}, c{text:?}),")?;
            }
        }
        writeln!(rust, "] }};")?;
    }
    Ok(rust)
}
