use super::*;

pub const CASES: &[Case] = &[("pegasus_entry_mapping_and_format_filter", pegasus_mapping)];

fn pegasus_mapping(suite: &Suite) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = suite.driver(dir.path())?;
    let fixture = pegasus();
    let (valid, unsupported) = (&fixture["packages"][0], &fixture["packages"][1]);
    let mapped = call!(service, "map", entry = valid);
    assert_eq!(mapped["sourceId"], "remote");
    assert!(regex::Regex::new(r"^rs-evox-c-[0-9a-f]{12}$")?.is_match(text(&mapped["id"])));
    for field in ["titleId", "title", "filename"] {
        assert_eq!(mapped[field], valid[field]);
    }
    assert_eq!(mapped["sha256"], valid["checksum"]);
    assert_eq!(mapped["url"], valid["downloadLinks"][0]["url"]);
    assert_eq!(mapped["format"], "PKG");
    assert_eq!(mapped["platform"], "ps5");
    assert_eq!(mapped["sizeBytes"], 0);
    assert_eq!(
        call!(service, "map", entry = unsupported)["format"],
        "FFPFSC"
    );
    assert_eq!(
        call!(
            service,
            "map",
            entry = patch(unsupported, json!({"format":"ZSTD"}))
        ),
        1
    );
    let ps4 = patch(
        valid,
        json!({"category":"FPKG","titleId":"CUSA01010","sizeBytes":128,
        "filename":"example.pkg","downloadSource":"https://example.org/release"}),
    );
    let mapped = call!(service, "map", entry = ps4);
    assert_eq!(mapped["format"], "FPKG");
    assert_eq!(mapped["platform"], "ps4");
    assert_eq!(mapped["sizeBytes"], 128);
    assert_eq!(mapped["browserUrl"], ps4["downloadSource"]);
    for suffix in ["rar", "zip", "7z"] {
        let changes = if suffix == "7z" {
            json!({"filename":"game.7z"})
        } else {
            json!({"filename":format!("game.{suffix}"),"category":"Game folder","extractedBytes":41})
        };
        assert_eq!(
            call!(service, "map", entry = patch(valid, changes))["compression"],
            suffix
        );
    }
    for changes in [
        json!({"titleId":"../bad"}),
        json!({"filename":"..\\unsafe.pkg"}),
        json!({"checksum":"xyz"}),
        json!({"sizeBytes":-1}),
        json!({"downloadLinks":[{"url":"http://example.org/test.pkg"}]}),
        json!({"downloadLinks":[{"url":"https://user:secret@example.org/test.pkg"}]}),
    ] {
        assert_eq!(call!(service, "map", entry = patch(valid, changes)), -1);
    }
    Ok(())
}
