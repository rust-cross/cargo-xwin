// Vendored from `xwin` v0.10.0 (https://github.com/Jake-Shadle/xwin).
// Copyright (c) 2021 Jake Shadle
// Dual-licensed under Apache-2.0 OR MIT; see `LICENSE-APACHE` and `LICENSE-MIT` in this directory.
// Modified for `cargo-xwin`: removed the temp-dir, unpack-marker and non-splat operations; buffers
// use `Arc<[u8]>` instead of `bytes`; the retry count comes from `--xwin-http-retries`; SDK links
// are created after all payloads are splatted; spaces in payload URLs are percent-encoded.

use super::{
    Path, PathBuf, PayloadKind, SplatConfig, WorkItem, download,
    splat::{self, SdkHeaders},
    unpack,
    util::Sha256,
};
use anyhow::{Context as _, Error};
use fs_err as fs;
use std::sync::{Arc, Mutex};

pub(crate) struct Ctx {
    pub work_dir: PathBuf,
    pub client: ureq::Agent,
    hide_progress: bool,
    pub http_retry: u32,
}

impl Ctx {
    pub(crate) fn with_dir(
        mut work_dir: PathBuf,
        client: ureq::Agent,
        http_retry: u32,
    ) -> Result<Self, Error> {
        work_dir.push("dl");
        fs::create_dir_all(&work_dir)?;
        work_dir.pop();
        work_dir.push("unpack");
        fs::create_dir_all(&work_dir)?;
        work_dir.pop();

        Ok(Self {
            work_dir,
            client,
            hide_progress: false,
            http_retry,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_hidden_progress(
        work_dir: PathBuf,
        client: ureq::Agent,
        http_retry: u32,
    ) -> Result<Self, Error> {
        let mut ctx = Self::with_dir(work_dir, client, http_retry)?;
        ctx.hide_progress = true;
        Ok(ctx)
    }

    pub(crate) fn draw_target(&self) -> indicatif::ProgressDrawTarget {
        if self.hide_progress {
            indicatif::ProgressDrawTarget::hidden()
        } else {
            indicatif::ProgressDrawTarget::stdout()
        }
    }

    pub(crate) fn get_and_validate<P>(
        &self,
        url: impl AsRef<str>,
        path: &P,
        checksum: Option<Sha256>,
        mut progress: indicatif::ProgressBar,
    ) -> Result<Arc<[u8]>, Error>
    where
        P: AsRef<Path> + std::fmt::Debug,
    {
        let cache_path = self.work_dir.join("dl").join(path.as_ref());
        // Some manifest payload URLs contain raw spaces, which aren't valid in a URI
        // https://github.com/Jake-Shadle/xwin/issues/188
        let url = url.as_ref().replace(' ', "%20");

        if cache_path.exists() {
            tracing::debug!("verifying existing cached dl file");

            match fs::read(&cache_path) {
                Ok(contents) => {
                    if let Some(expected) = &checksum {
                        let chksum = Sha256::digest(&contents);

                        if chksum != *expected {
                            tracing::warn!(
                                "checksum mismatch, expected {expected} != actual {chksum}",
                            );
                        } else {
                            progress.inc_length(contents.len() as u64);
                            progress.inc(contents.len() as u64);
                            return Ok(Arc::from(contents));
                        }
                    } else {
                        progress.inc_length(contents.len() as u64);
                        progress.inc(contents.len() as u64);
                        return Ok(Arc::from(contents));
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to read cached file");
                }
            }
        }

        struct ProgressCopy {
            progress: indicatif::ProgressBar,
            inner: Vec<u8>,
            failed: usize,
            written: usize,
        }

        impl std::io::Write for ProgressCopy {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.written += buf.len();
                if self.failed == 0 {
                    self.progress.inc(buf.len() as u64);
                } else if self.written > self.failed {
                    self.progress.inc((self.written - self.failed) as u64);
                    self.failed = 0;
                }

                self.inner.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        enum DownloadError {
            Ureq(ureq::Error),
            Io(std::io::Error),
            Retry((Vec<u8>, indicatif::ProgressBar)),
        }

        let try_download = |mut body: Vec<u8>,
                            progress: indicatif::ProgressBar|
         -> Result<Vec<u8>, DownloadError> {
            let res = self
                .client
                .get(url.as_str())
                .call()
                .map_err(DownloadError::Ureq)?;

            let content_length: u64 = res
                .headers()
                .get("content-length")
                .and_then(|header| header.to_str().ok()?.parse().ok())
                .unwrap_or_default();

            if body.capacity() > 0 {
                if body.capacity() as u64 != content_length {
                    tracing::warn!(
                        url = url.as_str(),
                        "a previous HTTP GET had a content-length of {}, but we now received a content-length of {content_length}",
                        body.capacity()
                    );

                    if body.capacity() as u64 > content_length {
                        progress.inc_length(body.capacity() as u64 - content_length);
                    } else {
                        body.reserve(content_length as usize - body.capacity());
                    }
                }
            } else {
                body.reserve(content_length as usize);
                progress.inc_length(content_length);
            }

            let failed = body.len();
            body.clear();

            let mut pc = ProgressCopy {
                progress,
                inner: body,
                failed,
                written: 0,
            };

            let res = std::io::copy(&mut res.into_body().as_reader(), &mut pc);
            let body = pc.inner;

            match res {
                Ok(_) => Ok(body),
                Err(ref err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    Err(DownloadError::Retry((body, pc.progress)))
                }
                Err(err) => Err(DownloadError::Io(err)),
            }
        };

        let total = self.http_retry.saturating_add(1);
        let mut tries = total;
        let mut body = Vec::new();

        while tries > 0 {
            match try_download(body, progress) {
                Ok(body) => {
                    if let Some(expected) = checksum {
                        let chksum = Sha256::digest(&body);

                        anyhow::ensure!(
                            chksum == expected,
                            "checksum mismatch, expected {expected} != actual {chksum}"
                        );
                    }

                    if let Some(parent) = cache_path.parent() {
                        fs::create_dir_all(parent)?;
                    }

                    fs::write(&cache_path, &body)?;
                    return Ok(Arc::from(body));
                }
                Err(DownloadError::Retry((b, prog))) => {
                    tries -= 1;
                    body = b;
                    progress = prog;

                    if tries > 0 {
                        tracing::warn!(
                            url = url.as_str(),
                            "HTTP GET failed to retrieve entire body, retrying"
                        );
                    }
                }
                Err(DownloadError::Ureq(err)) => {
                    return Err(err)
                        .with_context(|| format!("HTTP GET request for {} failed", url.as_str()));
                }
                Err(DownloadError::Io(err)) => {
                    return Err(err)
                        .with_context(|| format!("failed to retrieve body for {}", url.as_str()));
                }
            }
        }

        anyhow::bail!(
            "failed to retrieve {} after {total} tries due to I/O failures reading the response body, try using --xwin-http-retries to increase the retry count",
            url.as_str()
        );
    }

    pub(crate) fn execute(
        &self,
        payloads: Vec<WorkItem>,
        sdk_version: &str,
        arches: u32,
        variants: u32,
        mut config: SplatConfig,
    ) -> Result<(), Error> {
        use rayon::prelude::*;

        let crt_ft = Mutex::new(None);
        let atl_ft = Mutex::new(None);

        let splat_roots = splat::prep_splat(&self.work_dir, &config.output)?;

        // Detect if the output root directory is case sensitive or not;
        // if it's not, disable symlinks as they won't work
        let enable_symlinks = if config.enable_symlinks {
            let test_path = splat_roots.root.join("BIG.xwin");
            fs::write(&test_path, "").with_context(|| {
                format!("failed to write case-sensitivity test file {test_path}")
            })?;

            let enable_symlinks = if fs::read(splat_roots.root.join("big.xwin")).is_ok() {
                tracing::warn!(
                    "detected splat root '{}' is on a case-insensitive file system, disabling symlinks",
                    splat_roots.root
                );
                false
            } else {
                true
            };

            let _ = fs::remove_file(test_path);
            config.enable_symlinks = enable_symlinks;
            enable_symlinks
        } else {
            false
        };

        let sdk_headers: Vec<SdkHeaders> = payloads
            .into_par_iter()
            .map(|wi| -> Result<Option<SdkHeaders>, Error> {
                let Some(payload_contents) = download::download(self, &wi)? else {
                    wi.progress.abandon_with_message("MSI with no cabs");
                    return Ok(None);
                };

                let ft = unpack::unpack(self, &wi, payload_contents)?;

                let sdk_headers =
                    splat::splat(&config, &splat_roots, &wi, &ft, arches, variants)
                        .with_context(|| format!("failed to splat {}", wi.payload.filename))?;

                match wi.payload.kind {
                    PayloadKind::CrtHeaders => *crt_ft.lock().unwrap() = Some(ft),
                    PayloadKind::AtlHeaders => *atl_ft.lock().unwrap() = Some(ft),
                    _ => {}
                }

                Ok(sdk_headers)
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();

        splat::finalize_sdk_links(&splat_roots, sdk_version, enable_symlinks)?;

        if enable_symlinks {
            let crt_ft = crt_ft.into_inner().unwrap();
            let atl_ft = atl_ft.into_inner().unwrap();

            splat::finalize_splat(self, &splat_roots, sdk_headers, crt_ft, atl_ft)?;
        }

        Ok(())
    }
}
