use super::*;
use flate2::{Compression, write::GzEncoder};
use tar::{Builder, Header};

fn append(out: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, bytes: &[u8]) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    out.append_data(&mut header, path, bytes)?;
    Ok(())
}

// Never extract the snapshot or put unmasked credentials in the JSON summaries.
pub(super) fn full(db: &Connection, sqlite: &[u8]) -> Result<Response> {
    let now = chrono::Utc::now();
    let stamp = now.format("%Y-%m-%dT%H-%M-%S");
    let folder = format!("omniroute-export-{stamp}");
    let mut archive = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    append(&mut archive, &format!("{folder}/storage.sqlite"), sqlite)?;
    let mut settings = dashboard::values(db, "settings")?;
    settings.retain(|k, v| portable_setting(k, v));
    let providers = native::rows(
        db,
        "SELECT id,provider,name,auth_type,is_active,email,created_at FROM provider_connections",
        [],
    )?;
    let keys = native::rows(
        db,
        "SELECT id,name,substr(coalesce(key_prefix,key),1,8) prefix,machine_id,created_at FROM api_keys",
        [],
    )?;
    let manifest = json!({"exportedAt":now,"version":env!("CARGO_PKG_VERSION"),"format":"omniroute-full-backup-v1",
      "contents":["storage.sqlite - Full database","settings.json - Key-value settings","combos.json - Combo configurations","providers.json - Provider connections (no credentials)","api-keys.json - API key metadata (masked)"]});
    for (name, value) in [
        ("metadata", manifest),
        ("combos", json!(dashboard::combo_rows(db)?)),
        ("providers", json!(providers)),
        ("api-keys", json!(keys)),
        ("settings", json!(settings)),
    ] {
        append(
            &mut archive,
            &format!("{folder}/{name}.json"),
            &serde_json::to_vec_pretty(&value)?,
        )?;
    }
    let blob = archive.into_inner()?.finish()?;
    Ok((
        [
            ("content-type", "application/gzip".to_owned()),
            ("cache-control", "no-store".to_owned()),
            (
                "content-disposition",
                format!("attachment; filename=\"omniroute-full-backup-{stamp}.tar.gz\""),
            ),
        ],
        blob,
    )
        .into_response())
}
