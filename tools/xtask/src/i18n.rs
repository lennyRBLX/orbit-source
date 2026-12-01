use super::read;
use crate::embed::notification_messages;
use anyhow::{Context, Result, anyhow, ensure};
use icu_collator::Collator;
use icu_locale::{Locale, locale};
use icu_plurals::PluralRules;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, fs, path::Path, sync::LazyLock};
use swc_common::{FileName, SourceMap};
use swc_ecma_ast::{CallExpr, Callee, Expr, Lit};
use swc_ecma_parser::{Syntax, TsSyntax, parse_file_as_module};
use swc_ecma_visit::{Visit, VisitWith};
use walkdir::WalkDir;

const LANGUAGES: &[&str] = &[
    "ar", "cs", "da", "de", "el", "es", "fi", "fr", "hu", "id", "it", "ja", "ko", "nb", "nl", "pl",
    "pt-BR", "pt-PT", "ro", "ru", "sv", "tr", "uk", "zh-Hans", "zh-Hant",
];
type Table = Map<String, Value>;

#[derive(Default)]
struct Messages(Table);

impl Messages {
    fn add(&mut self, key: &str) {
        if !key.trim().is_empty() && !self.0.contains_key(key) {
            self.0.insert(key.into(), json!(key));
        }
    }
}

fn literal(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(Lit::Str(s)) => Some(s.value.to_string_lossy().into_owned()),
        Expr::Tpl(t) if t.exprs.is_empty() => Some(
            t.quasis
                .first()?
                .cooked
                .as_ref()?
                .to_string_lossy()
                .into_owned(),
        ),
        _ => None,
    }
}

impl Visit for Messages {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Expr(expr) = &call.callee
            && let Expr::Ident(id) = expr.as_ref()
        {
            let arg = |i: usize| {
                let arg = call.args.get(i).filter(|arg| arg.spread.is_none())?;
                literal(&arg.expr)
            };
            match id.sym.as_ref() {
                "t" | "rich" => {
                    if let Some(s) = arg(0) {
                        self.add(&s);
                    }
                }
                "tn" => {
                    if let (Some(one), Some(other)) = (arg(1), arg(2))
                        && !other.trim().is_empty()
                    {
                        self.0
                            .insert(other.clone(), json!({"one":one,"other":other}));
                    }
                }
                _ => {}
            }
        }
        call.visit_children_with(self);
    }
}

fn marked(text: &str, messages: &mut Messages) -> Result<()> {
    static MARKED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"/\* i18n \*/\s*c?("(?:[^"\\]|\\.)*")"#).unwrap());
    for captures in MARKED.captures_iter(text) {
        messages.add(&serde_json::from_str::<String>(&captures[1])?);
    }
    Ok(())
}

fn script(path: &Path, messages: &mut Messages) -> Result<()> {
    let text = read(path)?;
    marked(&text, messages)?;
    let map = SourceMap::default();
    let file = map.new_source_file(FileName::Real(path.into()).into(), text);
    let syntax = Syntax::Typescript(TsSyntax {
        tsx: path.extension().is_some_and(|e| e == "tsx"),
        ..Default::default()
    });
    let mut errors = Vec::new();
    let module = parse_file_as_module(&file, syntax, Default::default(), None, &mut errors)
        .map_err(|e| anyhow!("{}: {e:?}", path.display()))?;
    ensure!(errors.is_empty(), "{}: {errors:?}", path.display());
    module.visit_with(messages);
    Ok(())
}

// Decode escapes as bytes first. C strings can encode a UTF-8 character in separate hex escapes.
fn decode_c(token: &str) -> Vec<u8> {
    let mut input = token.as_bytes()[1..token.len() - 1]
        .iter()
        .copied()
        .peekable();
    let mut bytes = Vec::new();
    while let Some(byte) = input.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let Some(escape) = input.next() else {
            break;
        };
        let radix = match escape {
            b'x' if input.peek().is_some_and(u8::is_ascii_hexdigit) => 16,
            b'0'..=b'7' => 8,
            _ => 0,
        };
        if radix == 0 {
            bytes.push(match escape {
                b'n' => b'\n',
                b't' => b'\t',
                b'r' => b'\r',
                other => other,
            });
        } else {
            let mut value = if radix == 8 { escape - b'0' } else { 0 };
            for _ in 0..2 {
                let Some(digit) = input.peek().and_then(|b| (*b as char).to_digit(radix)) else {
                    break;
                };
                input.next();
                value = value.wrapping_mul(radix as u8).wrapping_add(digit as u8);
            }
            bytes.push(value);
        }
    }
    bytes
}

fn service(text: &str, messages: &mut Messages) {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s:/\*.*?\*/)|//[^\n]*|'(?:\\.|[^'\\])*'|"(?:\\(?s:.)|[^"\\])*""#).unwrap()
    });
    static SENTENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Z][a-z']").unwrap());
    static QUIET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(printf|fprintf|puts|fputs|perror|notify_console|_Static_assert|strstr|strcasecmp|curl_slist_append|diagnostics_stage|DLOG)\b").unwrap()
    });
    let mut strings = TOKENS
        .find_iter(text)
        .filter(|t| t.as_str().starts_with('"'))
        .peekable();
    while let Some(first) = strings.next() {
        let mut end = first.end();
        let mut value = decode_c(first.as_str());
        while let Some(token) = strings.next_if(|next| text[end..next.start()].trim().is_empty()) {
            value.extend(decode_c(token.as_str()));
            end = token.end();
        }
        let value = String::from_utf8_lossy(&value);
        let next = text[end..].chars().take(40).find(|c| !c.is_whitespace());
        if next.is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !SENTENCE.is_match(&value)
            || !value.trim().contains(' ')
            || value.contains('%')
            || value.contains("Benchmark")
            || value.contains("benchmark")
        {
            continue;
        }
        let start = text[..first.start()].rfind('\n').map_or(0, |p| p + 1);
        let stop = end + text[end..].find('\n').unwrap_or(text.len() - end);
        if !QUIET.is_match(&text[start..stop]) {
            messages.add(&value);
        }
    }
}

fn extract() -> Result<Table> {
    let mut messages = Messages::default();
    for english in notification_messages::english_messages(Path::new("."))
        .map_err(anyhow::Error::from_boxed)?
        .into_values()
    {
        messages.add(&english);
    }
    for folder in ["src", "backend", "crates/orbit-archive/src/backend"] {
        for file in WalkDir::new(folder).sort_by_file_name() {
            let file = file?;
            let path = file.path();
            match path.extension().and_then(|e| e.to_str()) {
                Some("ts" | "tsx") if folder == "src" => script(path, &mut messages)?,
                Some("c" | "cpp") if folder == "backend" && file.file_name() != "main.c" => {
                    service(&read(path)?, &mut messages)
                }
                Some("rs") if folder == "crates/orbit-archive/src/backend" => {
                    marked(&read(path)?, &mut messages)?
                }
                _ => {}
            }
        }
    }
    let genres: Vec<String> =
        serde_json::from_str(&read(Path::new("config/catalog-genres.json"))?)?;
    for group in genres {
        for genre in group.split(" / ").flat_map(|s| s.split(',')) {
            messages.add(genre.trim());
        }
    }
    let collator = Collator::try_new(locale!("en").into(), Default::default())?;
    let mut entries: Vec<_> = messages.0.into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| collator.compare(a, b));
    Ok(entries.into_iter().collect())
}

pub fn extract_file() -> Result<()> {
    let english = extract()?;
    fs::write(
        "i18n/en.json",
        serde_json::to_string_pretty(&english)? + "\n",
    )?;
    println!("i18n/en.json: {} strings", english.len());
    Ok(())
}

fn holes(text: &str) -> BTreeSet<&str> {
    static HOLES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{([a-zA-Z0-9_]+)\}").unwrap());
    HOLES
        .captures_iter(text)
        .map(|c| c.get(1).unwrap().as_str())
        .collect()
}

fn differences(code: &str, label: &str, from: &Table, to: &Table) -> bool {
    let diff: Vec<_> = from.keys().filter(|key| !to.contains_key(*key)).collect();
    if diff.is_empty() {
        return false;
    }
    println!(
        "{code}: {} {label}, e.g. {}",
        diff.len(),
        json!(&diff[..diff.len().min(3)])
    );
    true
}

pub fn check() -> Result<()> {
    let english = extract()?;
    let mut failed = false;
    for &code in LANGUAGES {
        let path = format!("i18n/{code}.json");
        let table: Table = if Path::new(&path).exists() {
            serde_json::from_str(&read(Path::new(&path))?).context(path)?
        } else {
            Table::new()
        };
        failed |= differences(code, "missing", &english, &table);
        failed |= differences(code, "no longer used", &table, &english);
        let locale: Locale = code.parse()?;
        let categories: Vec<_> = PluralRules::try_new_cardinal(locale.into())?
            .categories()
            .map(|c| format!("{c:?}").to_ascii_lowercase())
            .collect();
        for (key, source) in &english {
            let Some(value) = table.get(key) else {
                continue;
            };
            if let Some(text) = source.as_str() {
                if !value.as_str().is_some_and(|v| holes(text) == holes(v)) {
                    println!("{code}: {key:?} expected text with matching placeholders");
                    failed = true;
                }
            } else {
                for category in &categories {
                    let Some(form) = value.get(category).and_then(Value::as_str) else {
                        println!("{code}: {key:?} lacks the {category} form");
                        failed = true;
                        continue;
                    };
                    let mut wanted = holes(source["other"].as_str().unwrap());
                    let got = holes(form);
                    if !got.contains("count") {
                        wanted.remove("count");
                    }
                    if wanted != got {
                        println!("{code}: {key:?} {category} placeholders differ");
                        failed = true;
                    }
                }
            }
        }
    }
    ensure!(!failed, "translation checks failed");
    println!("All {} languages are complete.", LANGUAGES.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_preserves_plural_forms_and_literal_rules() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("screen.tsx");
        fs::write(
            &path,
            r#"const view = <p>{t("Submit")}{rich(`Details`)}{tn(n, "One file", "{count} files")}</p>;
            t("{count} files"); t(dynamic); t(`Skip ${dynamic}`); api.t("Skip member");
            const label = /* i18n */ "Save";"#,
        )?;
        let mut messages = Messages::default();
        script(&path, &mut messages)?;
        assert_eq!(
            json!(messages.0),
            json!({"Submit":"Submit", "Details":"Details", "Save":"Save",
            "{count} files":{"one":"One file","other":"{count} files"}})
        );
        Ok(())
    }

    #[test]
    fn service_extracts_adjacent_literals_and_filters_diagnostics() {
        let mut messages = Messages::default();
        service(
            r#"reply("Disk is " "full\xE2\x80\xA6");
            printf("Only for logs");
            reply("Skip a runtime " PREFIX);
            /* "Skip this comment" */"#,
            &mut messages,
        );
        assert_eq!(json!(messages.0), json!({"Disk is full…":"Disk is full…"}));
    }
}
