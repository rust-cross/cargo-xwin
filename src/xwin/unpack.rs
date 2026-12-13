// Vendored from `xwin` v0.10.0 (https://github.com/Jake-Shadle/xwin).
// Copyright (c) 2021 Jake Shadle
// Dual-licensed under Apache-2.0 OR MIT; see `LICENSE-APACHE` and `LICENSE-MIT` in this directory.
// Modified for `cargo-xwin`: removed the `.unpack` marker cache; updated to `zip` 9.x and
// `std::sync::Mutex`; rejects VSIX and MSI entries whose extracted path is not plain relative
// names.

use super::{Ctx, Error, Path, PathBuf, WorkItem, download::PayloadContents};
use anyhow::Context as _;
use fs_err as fs;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Debug)]
pub(crate) struct FileTree {
    pub(crate) files: Vec<(PathBuf, u64)>,
    pub(crate) dirs: Vec<(PathBuf, FileTree)>,
}

impl FileTree {
    fn new() -> Self {
        Self {
            files: Vec::new(),
            dirs: Vec::new(),
        }
    }

    fn push(&mut self, path: &Path, size: u64) {
        let fname = path.file_name().unwrap();
        let mut tree = self;

        for comp in path.iter() {
            if comp != fname {
                #[allow(clippy::single_match_else)]
                match tree.dirs.iter().position(|(dir, _tree)| dir == comp) {
                    Some(t) => tree = &mut tree.dirs[t].1,
                    None => {
                        tree.dirs.push((comp.into(), FileTree::new()));
                        tree = &mut tree.dirs.last_mut().unwrap().1;
                    }
                }
            } else {
                tree.files.push((fname.into(), size));
            }
        }
    }

    pub(crate) fn stats(&self) -> (u32, u64) {
        self.dirs.iter().fold(
            (
                self.files.len() as u32,
                self.files.iter().map(|(_, size)| *size).sum(),
            ),
            |(num_files, size), tree| {
                let stats = tree.1.stats();
                (num_files + stats.0, size + stats.1)
            },
        )
    }

    pub(crate) fn subtree(&self, path: &Path) -> Option<&FileTree> {
        let mut tree = self;

        for comp in path.iter() {
            tree = &tree.dirs.iter().find(|dir| dir.0 == comp)?.1;
        }

        Some(tree)
    }
}

pub(crate) fn unpack(
    ctx: &Ctx,
    item: &WorkItem,
    contents: PayloadContents,
) -> Result<FileTree, Error> {
    item.progress.reset();
    item.progress.set_message("📂 unpacking...");

    let output_dir = ctx.work_dir.join("unpack").join(&item.payload.filename);
    if output_dir.exists() {
        fs::remove_dir_all(&output_dir)
            .with_context(|| format!("unable to remove existing unpack dir '{output_dir}'"))?;
    }
    fs::create_dir_all(&output_dir)
        .with_context(|| format!("unable to create unpack dir '{output_dir}'"))?;

    let pkg = &item.payload.filename;

    let tree = match contents {
        PayloadContents::Vsix(vsix) => {
            let mut tree = FileTree::new();

            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(vsix))
                .with_context(|| format!("invalid zip {pkg}"))?;

            // VSIX files are zip files whose actual files live under "Contents"
            let mut to_extract = Vec::new();
            let mut total_uncompressed = 0;

            for findex in 0..zip.len() {
                let file = zip.by_index_raw(findex)?;
                let fname = file.name()?;

                if fname.starts_with("Contents/")
                    && (fname.contains("lib") || fname.contains("include"))
                {
                    // Only the components from the first `lib`/`include` onward
                    // are written, so validate exactly those
                    let rel_path: PathBuf = Path::new(fname.as_ref())
                        .components()
                        .skip_while(|comp| comp.as_str() != "lib" && comp.as_str() != "include")
                        .collect();
                    anyhow::ensure!(
                        rel_path
                            .components()
                            .all(|comp| matches!(comp, camino::Utf8Component::Normal(_))),
                        "unsafe zip entry path '{fname}' in {pkg}"
                    );
                    to_extract.push((findex, rel_path));
                    total_uncompressed += file.size();
                }
            }

            item.progress.set_length(total_uncompressed);

            for (findex, rel_path) in to_extract {
                let mut file = zip.by_index(findex)?;
                let file_name = file.name()?.into_owned();
                let fs_path = output_dir.join(&rel_path);

                if let Some(parent) = fs_path.parent()
                    && !parent.exists()
                {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("unable to create unpack dir '{parent}'"))?;
                }

                let mut dest = fs::File::create(&fs_path).with_context(|| {
                    format!("unable to create {fs_path} to decompress {file_name} from {pkg}")
                })?;

                let decompressed = std::io::copy(&mut file, &mut dest).with_context(|| {
                    format!("unable to decompress {file_name} from {pkg} to {fs_path}")
                })?;

                item.progress.inc(decompressed);

                let tree_path = fs_path.strip_prefix(&output_dir).unwrap();
                tree.push(tree_path, decompressed);
            }

            tree
        }
        PayloadContents::Msi { msi, mut cabs } => {
            let mut msi = msi::Package::open(std::io::Cursor::new(msi))
                .with_context(|| format!("unable to read MSI from {pkg}"))?;

            // Many filenames in MSI tables have a short-name prefix separated with `|`
            #[inline]
            fn fix_name(name: &msi::Value) -> Result<&str, Error> {
                let name = name.as_str().context("filename is not a string")?;
                Ok(name.rsplit_once('|').map_or(name, |(_, real)| real))
            }

            let components = {
                let directories: BTreeMap<String, (Option<String>, PathBuf)> = msi
                    .select_rows(msi::Select::table("Directory"))
                    .with_context(|| format!("MSI {pkg} has no 'Directory' table"))?
                    .map(|row| -> Result<_, Error> {
                        // Columns: 0 - Directory, 1 - Directory_Parent, 2 - DefaultDir
                        anyhow::ensure!(row.len() >= 3, "invalid row in 'Directory'");

                        let id = row[0]
                            .as_str()
                            .context("directory name is not a string")?
                            .to_owned();
                        let parent = row[1].as_str().map(String::from);
                        let path = PathBuf::from(fix_name(&row[2])?);

                        Ok((id, (parent, path)))
                    })
                    .collect::<Result<_, _>>()
                    .with_context(|| format!("unable to read directories for {pkg}"))?;

                // Rewrite `Program Files/Windows Kits/10/Lib/10.0.19041.0/um/x64`
                // to `lib/um/x64`
                fn build_dir(
                    dirs: &BTreeMap<String, (Option<String>, PathBuf)>,
                    id: &str,
                    dir: &mut PathBuf,
                ) {
                    let Some((parent, path)) = dirs.get(id) else {
                        tracing::warn!("unable to find directory {id}");
                        return;
                    };

                    match path.file_name() {
                        Some("Lib") => dir.push("lib"),
                        Some("Include") => dir.push("include"),
                        other => {
                            if let Some(parent) = parent {
                                build_dir(dirs, parent, dir);
                            }

                            if let Some(other) = other
                                // Ignore the SDK version directory between Lib/Include and subdirs
                                && !other.starts_with(|c: char| c.is_ascii_digit())
                            {
                                dir.push(other);
                            }
                        }
                    }
                }

                msi.select_rows(msi::Select::table("Component"))
                    .with_context(|| format!("MSI {pkg} has no 'Component' table"))?
                    .map(|row| -> Result<_, Error> {
                        // Columns: 0 - Component, 1 - ComponentId, 2 - Directory_
                        anyhow::ensure!(row.len() >= 3, "invalid row in 'Component'");

                        let component_id = row[0]
                            .as_str()
                            .context("component id is not a string")?
                            .to_owned();

                        let mut dir = PathBuf::new();
                        build_dir(
                            &directories,
                            row[2]
                                .as_str()
                                .context("component directory is not a string")?,
                            &mut dir,
                        );

                        Ok((component_id, dir))
                    })
                    .collect::<Result<BTreeMap<_, _>, _>>()
                    .with_context(|| format!("unable to read components for {pkg}"))?
            };

            anyhow::ensure!(
                !cabs.is_empty(),
                "no cab files were referenced by the MSI {pkg}"
            );

            for cab in &cabs {
                cab::Cabinet::new(std::io::Cursor::new(Arc::clone(&cab.content)))
                    .with_context(|| format!("CAB {} is invalid", cab.path))?;
            }
            cabs.sort_by_key(|a| a.sequence);

            struct CabFile {
                id: String,
                name: PathBuf,
                size: u64,
                sequence: u32,
            }

            let (files, uncompressed) = {
                let mut uncompressed = 0u64;
                let mut files: Vec<_> = msi
                    .select_rows(msi::Select::table("File"))
                    .with_context(|| format!("MSI {pkg} has no 'File' table"))?
                    .filter_map(|row| -> Option<Result<_, Error>> {
                        // Columns: 0 - File Id, 1 - Component_, 2 - FileName, 3 - FileSize, 7 - Sequence
                        if row.len() < 8 {
                            return Some(Err(anyhow::anyhow!("invalid row in 'File'")));
                        }

                        #[allow(clippy::blocks_in_conditions)]
                        let (dir, fname, id, seq, size) = match (|| -> Result<_, Error> {
                            let fname = fix_name(&row[2])?;
                            let dir = components
                                .get(row[1].as_str().context("component id was not a string")?)
                                .with_context(|| {
                                    format!("file {} referenced an unknown component", row[2])
                                })?;

                            let size = row[3].as_int().context("size is not an integer")? as u64;
                            let id = row[0].as_str().context("File (id) is not a string")?;
                            let seq = row[7].as_int().context("sequence is not an integer")? as u32;

                            Ok((dir, fname, id, seq, size))
                        })() {
                            Ok(items) => items,
                            Err(e) => return Some(Err(e)),
                        };

                        if matches!(
                            dir.components().next(),
                            Some(camino::Utf8Component::Normal(
                                "Catalogs" | "bin" | "Source" | "SourceDir"
                            ))
                        ) {
                            return None;
                        }

                        let name = dir.join(fname);
                        if !name
                            .components()
                            .all(|comp| matches!(comp, camino::Utf8Component::Normal(_)))
                        {
                            return Some(Err(anyhow::anyhow!(
                                "unsafe MSI file path '{name}' in {pkg}"
                            )));
                        }

                        uncompressed += size;

                        Some(Ok(CabFile {
                            id: id.to_owned(),
                            name,
                            sequence: seq,
                            size,
                        }))
                    })
                    .collect::<Result<Vec<_>, Error>>()
                    .with_context(|| format!("unable to read 'File' metadata for {pkg}"))?;

                files.sort_by_key(|a| a.sequence);

                (files, uncompressed)
            };

            item.progress.set_length(uncompressed);

            // Split files into roughly equal sized chunks and decompress in parallel
            struct Chunk {
                cab: Arc<[u8]>,
                cab_index: usize,
                files: Vec<CabFile>,
                chunk_size: u64,
            }

            let mut chunks = vec![Chunk {
                cab: Arc::clone(&cabs[0].content),
                cab_index: 0,
                files: Vec::new(),
                chunk_size: 0,
            }];

            let mut cur_chunk = 0;
            let mut cur_cab = 0;
            const CHUNK_SIZE: u64 = 1024 * 1024;

            for file in files {
                let chunk = &mut chunks[cur_chunk];

                if chunk.chunk_size + file.size < CHUNK_SIZE
                    && file.sequence <= cabs[cur_cab].sequence
                {
                    chunk.chunk_size += file.size;
                    chunk.files.push(file);
                } else {
                    let cab = if file.sequence <= cabs[cur_cab].sequence {
                        Arc::clone(&chunk.cab)
                    } else {
                        match cabs[cur_cab + 1..]
                            .iter()
                            .position(|cab| file.sequence <= cab.sequence)
                        {
                            Some(i) => cur_cab += i + 1,
                            None => anyhow::bail!(
                                "unable to find cab file containing {} {}",
                                file.name,
                                file.sequence
                            ),
                        }

                        Arc::clone(&cabs[cur_cab].content)
                    };

                    cur_chunk += 1;
                    chunks.push(Chunk {
                        cab,
                        cab_index: cur_cab,
                        chunk_size: file.size,
                        files: vec![file],
                    });
                }
            }

            use rayon::prelude::*;

            let tree = Mutex::new(FileTree::new());

            chunks
                .into_par_iter()
                .try_for_each(|chunk| -> Result<(), Error> {
                    let mut cab = cab::Cabinet::new(std::io::Cursor::new(chunk.cab)).unwrap();
                    let cab_path = &cabs[chunk.cab_index].path;

                    for file in chunk.files {
                        let mut cab_file = cab.read_file(file.id.as_str()).with_context(|| {
                            format!("unable to read '{}' from {cab_path}", file.name)
                        })?;

                        let unpack_path = output_dir.join(&file.name);

                        if let Some(parent) = unpack_path.parent()
                            && !parent.exists()
                        {
                            fs::create_dir_all(parent)?;
                        }

                        let unpacked_file = fs::File::create(&unpack_path)?;
                        let size = std::io::copy(
                            &mut cab_file,
                            &mut item.progress.wrap_write(unpacked_file),
                        )?;

                        tree.lock().unwrap().push(&file.name, size);
                    }

                    Ok(())
                })?;

            tree.into_inner().unwrap()
        }
    };

    item.progress.finish_with_message("unpacked");

    Ok(tree)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::xwin::{Payload, PayloadKind, util::Sha256};
    use std::io::Write;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    fn build_vsix(entries: &[(&str, &[u8])]) -> Arc<[u8]> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, content) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(content).unwrap();
            }
            writer.finish().unwrap();
        }
        Arc::from(buf.into_inner())
    }

    #[test]
    fn unpack_vsix_extracts_headers_and_libs() {
        let temp = tempfile::tempdir().unwrap();
        let work_dir = PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let ctx = Ctx::with_hidden_progress(work_dir.clone(), ureq::Agent::new_with_defaults(), 0)
            .unwrap();

        let vsix = build_vsix(&[
            (
                "Contents/VC/Tools/MSVC/14.40/include/vcruntime.h",
                b"// header",
            ),
            (
                "Contents/VC/Tools/MSVC/14.40/lib/x64/libcmt.lib",
                b"lib-bytes",
            ),
            ("Contents/VC/Tools/MSVC/14.40/bin/cl.exe", b"ignored-bin"),
            ("catalog.json", b"{}"),
        ]);

        let item = WorkItem {
            progress: indicatif::ProgressBar::hidden(),
            payload: Payload {
                filename: PathBuf::from("crt.vsix"),
                sha256: Sha256::digest(&vsix),
                url: String::new(),
                kind: PayloadKind::CrtHeaders,
                target_arch: None,
                variant: None,
                cabs: Arc::from([]),
            },
        };

        let tree = unpack(&ctx, &item, PayloadContents::Vsix(vsix)).unwrap();
        assert_eq!(tree.stats().0, 2);
        assert!(tree.subtree(Path::new("include")).is_some());
        assert!(tree.subtree(Path::new("lib/x64")).is_some());

        let unpack_root = work_dir.join("unpack/crt.vsix");
        assert_eq!(
            fs::read(unpack_root.join("include/vcruntime.h")).unwrap(),
            b"// header"
        );
        assert_eq!(
            fs::read(unpack_root.join("lib/x64/libcmt.lib")).unwrap(),
            b"lib-bytes"
        );
        assert!(!unpack_root.join("bin/cl.exe").exists());
    }

    #[test]
    fn unpack_vsix_rejects_path_traversal_entry() {
        let temp = tempfile::tempdir().unwrap();
        let temp_root = PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let work_dir = temp_root.join("work");
        let ctx = Ctx::with_hidden_progress(work_dir, ureq::Agent::new_with_defaults(), 0).unwrap();

        // The full name stays inside the archive root, but the part written
        // after the leading components are dropped climbs out of the work dir.
        let vsix = build_vsix(&[("Contents/a/b/c/d/e/include/../../../../x/evil.h", b"pwn")]);
        let item = WorkItem {
            progress: indicatif::ProgressBar::hidden(),
            payload: Payload {
                filename: PathBuf::from("evil.vsix"),
                sha256: Sha256::digest(&vsix),
                url: String::new(),
                kind: PayloadKind::CrtHeaders,
                target_arch: None,
                variant: None,
                cabs: Arc::from([]),
            },
        };

        let err = unpack(&ctx, &item, PayloadContents::Vsix(vsix)).unwrap_err();
        assert!(
            err.to_string().contains("unsafe zip entry path"),
            "unexpected error: {err:#}"
        );
        assert!(!temp_root.join("x/evil.h").exists());
    }
}
