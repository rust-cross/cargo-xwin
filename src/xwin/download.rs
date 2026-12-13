// Vendored from `xwin` v0.10.0 (https://github.com/Jake-Shadle/xwin).
// Copyright (c) 2021 Jake Shadle
// Dual-licensed under Apache-2.0 OR MIT; see `LICENSE-APACHE` and `LICENSE-MIT` in this directory.
// Modified for `cargo-xwin`: CAB payloads are attached during package selection instead of being
// looked up by checksum; buffers use `Arc<[u8]>` instead of `bytes`.

use super::{Cab, Ctx, Error, PathBuf, WorkItem};
use anyhow::Context as _;
use std::sync::Arc;

pub(crate) struct CabContents {
    pub(crate) path: PathBuf,
    pub(crate) content: Arc<[u8]>,
    pub(crate) sequence: u32,
}

pub(crate) enum PayloadContents {
    Vsix(Arc<[u8]>),
    Msi {
        msi: Arc<[u8]>,
        cabs: Vec<CabContents>,
    },
}

pub(crate) fn download(ctx: &Ctx, item: &WorkItem) -> Result<Option<PayloadContents>, Error> {
    item.progress.set_message("📥 downloading..");

    let contents = ctx.get_and_validate(
        &item.payload.url,
        &item.payload.filename,
        Some(item.payload.sha256.clone()),
        item.progress.clone(),
    )?;

    let pc = match item.payload.filename.extension() {
        Some("msi") => download_cabs(ctx, &item.payload.cabs, item, contents),
        Some("vsix") => Ok(Some(PayloadContents::Vsix(contents))),
        ext => anyhow::bail!("unknown extension {ext:?}"),
    };

    item.progress.finish_with_message("downloaded");

    pc
}

/// Each SDK MSI has 1 or more cab files associated with it containing the actual
/// data we need that must be downloaded separately and indexed from the MSI.
fn download_cabs(
    ctx: &Ctx,
    cabs: &[Cab],
    msi: &WorkItem,
    msi_content: Arc<[u8]>,
) -> Result<Option<PayloadContents>, Error> {
    use rayon::prelude::*;

    let msi_filename = &msi.payload.filename;

    let mut msi_pkg = msi::Package::open(std::io::Cursor::new(Arc::clone(&msi_content)))
        .with_context(|| format!("invalid MSI for {msi_filename}"))?;

    // The `Media` table contains the list of cabs by name, which we then need
    // to lookup in the list of payloads.
    // Columns: [DiskId, LastSequence, DiskPrompt, Cabinet, VolumeLabel, Source]
    let cab_files: Vec<_> = msi_pkg
        .select_rows(msi::Select::table("Media"))
        .with_context(|| format!("{msi_filename} does not contain a list of CAB files"))?
        .filter_map(|row| {
            // Columns:
            // 0 - DiskId
            // 1 - LastSequence
            // 2 - DiskPrompt
            // 3 - Cabinet name
            if row.len() >= 4 {
                // Most MSI files contain a NULL cabinet in the first position
                row[3]
                    .as_str()
                    .and_then(|s| row[1].as_int().map(|seq| (s, seq as u32)))
                    .and_then(|(name, seq)| {
                        let cab_name = name.trim_matches('"');

                        cabs.iter().find_map(|payload| {
                            (payload.filename == cab_name).then(|| {
                                (
                                    PathBuf::from(format!(
                                        "{}/{cab_name}",
                                        msi_filename.file_stem().unwrap(),
                                    )),
                                    payload.sha256.clone(),
                                    payload.url.clone(),
                                    seq,
                                )
                            })
                        })
                    })
            } else {
                None
            }
        })
        .collect();

    if cab_files.is_empty() {
        return Ok(None);
    }

    let cabs = cab_files
        .into_par_iter()
        .map(
            |(cab_name, chksum, url, sequence)| -> Result<CabContents, Error> {
                let cab_contents =
                    ctx.get_and_validate(url, &cab_name, Some(chksum), msi.progress.clone())?;
                Ok(CabContents {
                    path: cab_name,
                    content: cab_contents,
                    sequence,
                })
            },
        )
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Some(PayloadContents::Msi {
        msi: msi_content,
        cabs,
    }))
}
