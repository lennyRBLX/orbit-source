use anyhow::{Context, Result, ensure};
use clap::Parser;
use fancy_regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs, io,
    path::PathBuf,
    sync::LazyLock,
    thread,
    time::Duration,
};

struct Patterns {
    labels: Vec<(&'static str, Regex)>,
    short: Regex,
    wildcard: Regex,
    backport_fw: Regex,
    version: Regex,
}
fn label(expression: &str) -> Regex {
    Regex::new(&format!("(?i)(?<![a-z0-9]){expression}")).unwrap()
}
static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    labels: vec![
        ("titleId", label(r"(?:PPSA|CUSA)\d{5}(?!\d)")),
        (
            "firmware",
            label(
                r"(?:fw|firmware)[ _:.=-]*(\d{1,2}(?:[._](?:\d{1,2}|xx))?(?:[ ]*\+)?)(?![a-z0-9])",
            ),
        ),
        (
            "version",
            label(r"(?:v|ver\.?|version)[ _:.=-]*(\d{1,3}[._]\d{1,3}(?:[._]\d{1,3})?)(?![a-z0-9])"),
        ),
        ("backport", label(r"back[ _-]?port(?:ed|s)?(?![a-z0-9])")),
        (
            "region",
            label(r"(?:USA|EUR|EUROPE|JPN|JAPAN|ASIA)(?![a-z0-9])"),
        ),
    ],
    short: label(r"bp(?=[ _:.=(\[-]+(?:fw[ _:.=-]*)?\d{1,2}[._](?:\d{2}|xx)(?!\d))"),
    wildcard: label(r"(\d{1,2}[._]xx(?:[ ]*\+)?)(?![a-z0-9])"),
    backport_fw: label(r"(\d{1,2}[._](?:\d{2}|xx)(?:[ ]*\+)?)(?![a-z0-9]|\.\d)"),
    version: label(r"(\d{2,3}[._]\d{3}[._]\d{3})(?![a-z0-9]|\.\d)"),
});
struct Claim<'a> {
    field: &'static str,
    start: usize,
    end: usize,
    text: &'a str,
    value: String,
}
fn matches<'a>(pattern: &Regex, field: &'static str, component: &'a str) -> Result<Vec<Claim<'a>>> {
    pattern
        .captures_iter(component)
        .map(|result| {
            let cap = result?;
            let m = cap.get(0).unwrap();
            let value = cap
                .get(1)
                .map(|c| c.as_str().replace('_', "."))
                .unwrap_or_else(|| m.as_str().into());
            Ok(Claim {
                field,
                start: m.start(),
                end: m.end(),
                text: m.as_str(),
                value,
            })
        })
        .collect()
}
pub fn evidence(result: &Value) -> Result<Value> {
    let mut claims = Vec::new();
    let mut values: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut seen = HashSet::new();
    let archive = result["original"]["filename"].as_str().unwrap_or("");
    let files = result["inspection"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["path"].as_str());
    for (source, path) in
        std::iter::once(("archiveFilename", archive)).chain(files.map(|p| ("archiveMember", p)))
    {
        for component in path.split(['/', '\\']) {
            if component.is_empty() || !seen.insert((source, component)) {
                continue;
            }
            let mut found = Vec::new();
            for (key, pattern) in &PATTERNS.labels {
                found.extend(matches(pattern, key, component)?);
            }
            found.extend(matches(&PATTERNS.short, "backport", component)?);
            let firmware = if found.iter().any(|c| c.field == "backport") {
                &PATTERNS.backport_fw
            } else {
                &PATTERNS.wildcard
            };
            let version_applicable =
                source == "archiveFilename" || found.iter().any(|c| c.field == "titleId");
            for (key, pat) in [("firmware", firmware), ("version", &PATTERNS.version)] {
                if key == "version" && !version_applicable {
                    continue;
                }
                for candidate in matches(pat, key, component)? {
                    if !found
                        .iter()
                        .any(|c| c.field == key && (c.start..c.end).contains(&candidate.start))
                    {
                        found.push(candidate);
                    }
                }
            }
            for c in found {
                let mut hint = json!({"field":c.field,"value":c.value,"matchedText":c.text,"source":source,"component":component,"examplePath":path,"verified":false});
                if c.field == "backport" {
                    let prefix = &component[..c.start];
                    let suffix = &component[c.end..];
                    let start = prefix.char_indices().rev().nth(47).map_or(0, |(i, _)| i);
                    let end = c.end
                        + suffix
                            .char_indices()
                            .nth(48)
                            .map_or(suffix.len(), |(i, _)| i);
                    hint["context"] = component[start..end].into();
                    hint["value"] = "mentioned".into();
                } else {
                    values
                        .entry(c.field)
                        .or_default()
                        .insert(c.value.to_uppercase());
                }
                claims.push(hint);
            }
        }
    }
    let ambiguous = values
        .into_iter()
        .filter_map(|(k, vs)| (vs.len() > 1).then_some(k))
        .collect::<Vec<_>>();
    Ok(
        json!({"method":"Archive filename and listed member names only","compatibilityVerified":false,"claims":claims,"fieldsWithMultipleValues":ambiguous}),
    )
}
#[derive(Parser)]
#[command(about = "Collect unverified filename claims from an archive inspection report.")]
struct Args {
    #[arg(required_unless_present = "stdin", conflicts_with = "stdin")]
    report: Option<PathBuf>,
    #[arg(long, required_unless_present = "stdin", conflicts_with = "stdin")]
    output: Option<PathBuf>,
    #[arg(long, conflicts_with = "stdin")]
    watch: bool,
    /// Read a single inspection result as JSON on standard input.
    #[arg(long)]
    stdin: bool,
}
pub fn run(args: &[&str]) -> Result<()> {
    let options =
        Args::parse_from(std::iter::once("cargo xtask archive hints").chain(args.iter().copied()));
    if options.stdin {
        println!(
            "{}",
            evidence(&serde_json::from_reader(io::stdin().lock())?)?
        );
        return Ok(());
    }
    let report = options.report.unwrap().canonicalize()?;
    let out = options.output.unwrap();
    let mut published = None;
    loop {
        if out.exists() {
            ensure!(
                out.canonicalize()? != report,
                "output must differ from the original report"
            );
        }
        let input = fs::read(&report)?;
        let digest = options.watch.then(|| Sha256::digest(&input));
        if let Some((last, expected)) = &published
            && digest.as_ref() == Some(last)
            && crate::release::checksum(&out)
                .as_ref()
                .is_ok_and(|actual| actual == expected)
        {
            thread::sleep(Duration::from_secs(15));
            continue;
        }
        let data: Value = serde_json::from_slice(&input)?;
        drop(input);
        let mut rows = Vec::new();
        for r in data["results"].as_array().into_iter().flatten() {
            rows.push(json!({"releaseId":r.get("releaseId").context("missing releaseId")?,"game":r["game"],"archiveInspectionStatus":r["status"],"metadataHints":evidence(r)?}));
        }
        let output =
            json!({"sourceReport":report,"published":false,"applied":false,"results":rows});
        let mut body = serde_json::to_vec_pretty(&output)?;
        body.push(b'\n');
        crate::dependencies::write(&out, &body)?;
        if !options.watch || !matches!(data["phase"].as_str(), Some("running" | "stopping")) {
            break;
        }
        published = digest.map(|hash| (hash, format!("{:x}", Sha256::digest(&body))));
        thread::sleep(Duration::from_secs(15));
    }
    Ok(())
}
