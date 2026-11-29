mod bytes;
mod classify;
mod package;
mod quick_open;
mod range;
mod rar;
mod seven;

#[cfg(test)]
mod tests;

use anyhow::{Result, bail, ensure};
use clap::{ArgAction, Parser, ValueEnum};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::File;
use std::path::PathBuf;

use range::{Archive, Limits};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Compression {
    Rar,
    #[value(name = "7z")]
    SevenZip,
    All,
}

#[derive(Parser)]
#[command(about = "Inspect bounded RAR or 7z archive metadata and report layout evidence.")]
struct Options {
    /// Inspect an existing local archive.
    #[arg(long)]
    file: PathBuf,
    /// Title identifier to check against filenames (PPSA or CUSA plus five digits).
    #[arg(long)]
    title_id: String,
    /// Read a header password from a local file.
    #[arg(long)]
    password_file: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "all")]
    compression: Compression,
    #[arg(long, default_value_t = 8)]
    max_mib: u64,
    #[arg(long, default_value_t = 384)]
    max_requests: u64,
    #[arg(long, default_value_t = 300)]
    max_seconds: u64,
    /// Use 4 KiB below 256 MiB, and 32 KiB otherwise, when left at zero.
    #[arg(long, default_value_t = 0)]
    block_kib: u64,
    /// Skip RAR5 Quick Open prefetch hints.
    #[arg(long, action = ArgAction::SetTrue)]
    no_prefetch_headers: bool,
    /// Read fixed PS5 package headers inside stored 7z members.
    #[arg(long)]
    inspect_packages: bool,
}

impl Options {
    fn limits(&self, size: u64) -> Limits {
        let bytes = self.max_mib * 1024 * 1024;
        let block_kib = if self.block_kib != 0 {
            self.block_kib
        } else if size < 256 * 1024 * 1024 {
            4
        } else {
            32
        };
        Limits {
            bytes,
            requests: self.max_requests as usize,
            seconds: self.max_seconds,
            block: block_kib * 1024,
            retries: 0,
            prefetch: !self.no_prefetch_headers,
        }
    }
}

fn title_id_valid(title: &str) -> bool {
    title.len() == 9
        && (title.starts_with("PPSA") || title.starts_with("CUSA"))
        && title.as_bytes()[4..].iter().all(u8::is_ascii_digit)
}

fn error_code(error: &anyhow::Error) -> String {
    let message = error.to_string();
    if message.len() <= 100
        && message.starts_with(|c: char| c.is_ascii_lowercase())
        && message
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        message
    } else {
        "internal_archive_inspection_error".into()
    }
}

fn inspect(
    fp: &mut Archive<'_>,
    title: &str,
    compression: Compression,
    password: Option<&str>,
    inspect_packages: bool,
) -> Result<Value> {
    let signature = fp.read(0, 8.min(fp.size), false)?;
    let mut seen = HashSet::new();
    let passwords: Vec<_> = password
        .into_iter()
        .chain([
            "www.DLPSGAME.COM",
            "DLPSGAME.COM",
            "[DLPSGAME.COM]",
            "pippo",
            "SuperPSX",
            "downloadgameps3.com",
            "hako",
        ])
        .filter(|password| seen.insert(*password))
        .collect();

    let version5 = signature.starts_with(rar::RAR5);
    let mut detail;
    if compression != Compression::SevenZip && (version5 || signature.starts_with(rar::RAR4)) {
        let mut manifest = rar::inspect(fp, version5, &passwords)?;
        detail = classify::classify(&mut manifest.entries, title)?;
        detail["compression"] = json!("rar");
        detail["encrypted"] = json!(
            manifest.password.is_some() || manifest.entries.iter().any(|entry| entry.encrypted)
        );
        detail["headerPasswordVerified"] = json!(manifest.password.is_some());
        detail["headerPassword"] = json!(
            manifest
                .password
                .filter(|matched| Some(matched.as_str()) != password)
        );
        if let Some(prefetch) = manifest.quick_open {
            detail["quickOpenPrefetch"] = prefetch;
        }
    } else if compression != Compression::Rar && signature.starts_with(seven::MAGIC) {
        let mut manifest = seven::inspect(fp, &passwords)?;
        detail = classify::classify(&mut manifest.entries, title)?;
        detail["compression"] = json!("7z");
        detail["headerEncrypted"] = json!(manifest.password.is_some());
        detail["encrypted"] = json!(
            manifest.password.is_some() || manifest.entries.iter().any(|entry| entry.encrypted)
        );
        detail["headerPasswordVerified"] = json!(manifest.password.is_some());
        detail["headerPassword"] = json!(
            manifest
                .password
                .filter(|matched| Some(matched.as_str()) != password)
        );
        if inspect_packages
            && title.starts_with("PPSA")
            && detail["reason"] == "package_type_requires_review"
        {
            match package::probe(fp, &manifest.entries, &manifest.stored, title) {
                Ok(headers) => {
                    detail["packageHeaders"] = json!(headers);
                    detail["reason"] = Value::Null;
                    detail["format"] = json!("FPKG");
                }
                Err(error) => detail["packageProbeHeld"] = json!(error_code(&error)),
            }
        }
    } else {
        bail!("unsupported_archive_signature_or_compression");
    }
    detail["payloadExtractionTested"] = json!(false);
    detail["payloadPasswordVerified"] = json!(false);
    detail["consoleVerified"] = json!(false);
    detail["ranges"] = json!(fp.evidence);
    Ok(detail)
}

pub fn run(args: &[&str]) -> Result<()> {
    let options = Options::parse_from(
        std::iter::once("cargo xtask archive inspect").chain(args.iter().copied()),
    );
    ensure!(
        (1..=32).contains(&options.max_mib)
            && (1..=2000).contains(&options.max_requests)
            && (1..=3600).contains(&options.max_seconds)
            && options.block_kib <= 128,
        "invalid_batch_or_range_budgets"
    );
    let path = &options.file;
    let title = &options.title_id;
    ensure!(title_id_valid(title), "invalid_title_id");
    let password = options
        .password_file
        .as_ref()
        .map(std::fs::read_to_string)
        .transpose()?;
    let password = password
        .as_deref()
        .map(|s| s.trim_end_matches(['\r', '\n']));
    ensure!(
        password.is_none_or(|s| !s.is_empty() && s.len() <= 256),
        "invalid_archive_password_length"
    );
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "archive_path_must_be_a_regular_file");
    let mut archive = Archive::new(&mut file, metadata.len(), options.limits(metadata.len()));
    let detail = inspect(
        &mut archive,
        title,
        options.compression,
        password,
        options.inspect_packages,
    )?;
    let result = json!({"original": {"filename": path.file_name().map(|name| name.to_string_lossy())},
            "inspection": detail, "reason": detail["reason"],
            "status": if detail["reason"].is_null() && !detail["format"].is_null() { "verified" } else { "held" },
            "bytesReadUpperBound": archive.progress.bytes, "rangeRequests": archive.progress.requests});
    let mut result = result;
    result["metadataHints"] = crate::archive_hints::evidence(&result)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
